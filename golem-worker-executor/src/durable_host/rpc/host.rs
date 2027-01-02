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

use super::EphemeralRpcTarget;
use super::{WasmRpcEntry, WasmRpcEntryPayload, WasmRpcTargetActivation, discard_owned_rpc_input};
use crate::durable_host::DurabilityHost;
use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::attribution::with_import_access;
use crate::durable_host::authorization::targets::agent_worker_target;
use crate::durable_host::call_coordinator::capture_live_agent_authority_access;
use crate::durable_host::concurrent::DurableCallSession;
use crate::durable_host::concurrent::NotCancellable;
use crate::durable_host::concurrent::finish_span_in_memory;
use crate::durable_host::concurrent::record_released_resource_span;
use crate::durable_host::concurrent::{
    AccessClaimOptions, AccessorContext, CompletionDelivery, DeferredCallReplayOutcome,
    access_invocation_id,
};
use crate::durable_host::golem::agent::{
    lookup_agent_type_access, schema_value_tree_to_typed_constructor_parameters,
};
use crate::durable_host::golem::v1x::resolve_agent_owner;
use crate::preview2::golem::agent::host::HostWasmRpc;
use crate::preview2::golem::agent::host::RpcError;
use crate::preview2::golem::core::types::AgentError as WitAgentError;
use crate::services::HasWorker;
use crate::services::rpc::RpcError as InternalRpcError;
use crate::worker::target::keyed_target;
use crate::workerctx::{InvocationContextManagement, WorkerCtx};
use anyhow::Error;
use futures::FutureExt;
use futures::future::Either;
use golem_common::base_model::agent::AgentMode;
use golem_common::model::AgentFingerprint;
use golem_common::model::AgentId;
use golem_common::model::OwnedAgentId;
use golem_common::model::agent::{AgentTypeName, ParsedAgentKey, RegisteredAgentType};
use golem_common::model::card::owner::AgentOwnerLeafPattern;
use golem_common::model::card::owner::AgentOwnerPattern;
use golem_common::model::card::{AgentResourcePattern, AgentVerb};
use golem_common::model::component::ComponentName;
use golem_common::model::invocation_context::SpanId;
use golem_common::model::oplog::HostResponseGolemRpcCreate;
use golem_common::model::oplog::host_functions::GolemRpcResolveAgentType;
use golem_common::model::oplog::host_functions::GolemRpcWasmRpcBindSelf;
use golem_common::model::oplog::host_functions::{
    GolemAgentLookupAgentId, GolemRpcWasmRpcGetById, GolemRpcWasmRpcUpsert,
};
use golem_common::model::oplog::payload::HostRequestGolemRpcCreate;
use golem_common::model::oplog::payload::{
    HostRequestGolemAgentGetAgentType, HostResponseGolemRpcResolvedAgentType, RpcAgentTypeReference,
};
use golem_common::model::oplog::types::SerializableRpcError;
use golem_common::model::oplog::{DurableFunctionType, OplogIndex};
use golem_common::model::oplog::{HostRequestGolemApiAgentId, HostResponseGolemAgentLookupAgentId};
use golem_common::model::oplog::{HostRequestGolemRpcBindSelf, HostResponseGolemRpcUnit};
use golem_common::model::oplog::{HostRequestGolemRpcGetById, HostResponseGolemRpcCreated};
use golem_common::schema::agent::AgentTypeSchema;
use golem_schema::schema::wit::wire as core_wire;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::component::Component;
use std::collections::BTreeMap;
use std::sync::Arc;
use wasmtime::component::{Accessor, HasSelf, Resource};

#[cfg(test)]
mod tests;

fn rpc_agent_type_response(
    result: Result<Option<RegisteredAgentType>, String>,
) -> HostResponseGolemRpcResolvedAgentType {
    HostResponseGolemRpcResolvedAgentType {
        result: result.map(|registered| registered.as_ref().map(RpcAgentTypeReference::from)),
    }
}

/// The deployed agent type that a client invokes, with what each of its calls needs.
pub struct RemoteAgentType {
    registered: RegisteredAgentType,
    agent_type: Arc<AgentTypeSchema>,
    method_streams: Arc<BTreeMap<String, bool>>,
    owner: AgentOwnerPattern,
}

struct PreparedRpcBinding {
    payload: WasmRpcEntryPayload,
    ownership: super::UndeliveredRpcBinding,
}

impl PreparedRpcBinding {
    async fn deliver<U: Send + 'static, Ctx: WorkerCtx>(
        self,
        accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
        delivery: CompletionDelivery,
    ) -> anyhow::Result<Resource<WasmRpcEntry>> {
        let Self { payload, ownership } = self;
        let rep = ownership.rep.clone();
        let (on_consumed, host_ownership) = if accessor.has_guest_visible_subtask() {
            (
                Some(Box::new(move || ownership.transferred()) as Box<dyn FnOnce() + Send>),
                None,
            )
        } else {
            (None, Some(ownership))
        };
        let result = delivery
            .deliver_at_accessor_terminal_with_owned_result(
                accessor,
                || {
                    with_import_access(accessor, |mut access| {
                        let resource = access.get().table().push(WasmRpcEntry {
                            payload: Box::new(payload),
                        })?;
                        *rep.lock().unwrap() = Some(resource.rep());
                        Ok::<_, anyhow::Error>(resource)
                    })
                },
                Box::new(|_| {}),
                on_consumed,
            )
            .await;
        if result.is_ok()
            && let Some(ownership) = host_ownership
        {
            ownership.transferred();
        }
        result
    }
}

pub(super) async fn bind_self_access<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
) -> anyhow::Result<Result<(core_wire::AgentId, Resource<WasmRpcEntry>), RpcError>> {
    let invocation_id = access_invocation_id(accessor, accessor.getter())?;
    let prepared = with_import_access(accessor, |mut access| {
        let ctx = access.get();
        let golem_common::model::agent::ResolvedOwnerContext::Agent(agent) = ctx.owner_context()
        else {
            return Ok(Err(RpcError::RemoteAgentError(WitAgentError::InvalidType(
                "self binding requires a durable agent owner".to_string(),
            ))));
        };
        if ctx.agent_mode() != AgentMode::Durable {
            return Ok(Err(RpcError::RemoteAgentError(WitAgentError::InvalidType(
                agent.agent_type.0.clone(),
            ))));
        }
        let component = ctx.require_owner_component_metadata()?;
        let agent_type = Arc::new(
            component
                .metadata
                .find_agent_type_by_name(&agent.agent_type)
                .ok_or_else(|| anyhow::anyhow!("current agent type is missing"))?
                .clone(),
        );
        let streams = Arc::new(
            agent_type
                .methods
                .iter()
                .map(|method| {
                    component
                        .metadata
                        .agent_method_stream_metadata(&agent_type.type_name, &method.name)
                        .map(|metadata| (method.name.clone(), metadata.uses_streams()))
                        .ok_or_else(|| {
                            anyhow::anyhow!("current agent method streaming metadata is missing")
                        })
                })
                .collect::<anyhow::Result<BTreeMap<_, _>>>()?,
        );
        Ok::<_, anyhow::Error>(Ok((
            HostRequestGolemRpcBindSelf {
                remote_agent_id: *ctx.agent_id(),
                target_environment_id: ctx.owned_agent_id.environment_id,
                fingerprint: ctx
                    .public_state
                    .worker()
                    .get_initial_worker_metadata()
                    .fingerprint,
            },
            agent_type,
            streams,
            component.id,
            crate::durable_host::authorization::targets::agent_owner(ctx)?,
            ctx.attribution.capture(),
            ctx.tail_work_tracker().activity(),
        )))
    })?;
    let (request, agent_type, streams, component_id, owner, captured, activity) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => return Ok(Err(error)),
    };
    let (send, receive) = tokio::sync::oneshot::channel();
    accessor.spawn(async move |accessor| {
        captured
            .run(async move {
                let _activity = activity;
                let result = async {
                    let (mut handle, span, binding, ownership) =
                        super::start_rpc_binding_access::<_, _, GolemRpcWasmRpcBindSelf>(
                            accessor,
                            invocation_id,
                            request.clone(),
                            &request.remote_agent_id,
                            false,
                        )
                        .await?;
                    let creation_index = with_import_access(accessor, |mut access| {
                        (!access.get().state.snapshotting_mode).then(|| handle.start_index())
                    });
                    let delivery = 'binding: {
                        if !handle.is_live() {
                            match handle
                                .replay_access_deferred(accessor, accessor.getter())
                                .await?
                            {
                                DeferredCallReplayOutcome::Replayed(_, delivery) => {
                                    break 'binding delivery;
                                }
                                DeferredCallReplayOutcome::Incomplete(live) => handle = live,
                            }
                        }
                        handle
                            .complete_access_deferred(
                                accessor,
                                accessor.getter(),
                                HostResponseGolemRpcUnit {},
                            )
                            .await?
                            .1
                    };
                    Ok::<_, anyhow::Error>((
                        PreparedRpcBinding {
                            payload: WasmRpcEntryPayload {
                                remote_agent_id: OwnedAgentId::new(
                                    binding.target_environment_id,
                                    &binding.remote_agent_id,
                                ),
                                ephemeral: None,
                                span_id: span.span_id().clone(),
                                creation_index,
                                target_activation: WasmRpcTargetActivation::ReplayPending {
                                    target_fingerprint: binding.fingerprint,
                                    env: vec![],
                                    config: vec![],
                                },
                                remote_agent_type: agent_type,
                                remote_component_id: component_id,
                                remote_method_streams: streams,
                                remote_owner: owner,
                            },
                            ownership,
                        },
                        delivery,
                    ))
                }
                .await;
                match send.send(result) {
                    Ok(()) | Err(Ok(_)) => Ok(()),
                    Err(Err(error)) => Err(wasmtime::Error::from_anyhow(error)),
                }
            })
            .await
    })?;
    let (binding, delivery) = receive.await.map_err(|_| {
        WorkerExecutorError::runtime("self binding continuation ended without a result")
    })??;
    let id = binding.payload.remote_agent_id.agent_id;
    Ok(Ok((
        golem_component_host::agent::encode_agent_id(id),
        binding.deliver(accessor, delivery).await?,
    )))
}

pub(super) async fn upsert_access<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    agent_type_name: String,
    constructor: core_wire::SchemaValueTree,
) -> anyhow::Result<Result<Resource<WasmRpcEntry>, RpcError>> {
    let invocation_id = access_invocation_id(accessor, accessor.getter())?;
    let (
        types,
        components,
        environment,
        (component_id, revision),
        owner_environment,
        captured,
        activity,
        parent_invocation,
        constructor,
    ) = with_import_access(accessor, |mut access| {
        let ctx = access.get();
        let lookup_component = match ctx
            .check_rpc_admission("golem::rpc::wasm-rpc::upsert")
            .and_then(|()| Ok(ctx.agent_type_lookup_component()?))
        {
            Ok(lookup_component) => lookup_component,
            Err(error) => {
                discard_owned_rpc_input(constructor, ctx);
                return Err(error);
            }
        };
        Ok((
            ctx.agent_types_service().clone(),
            ctx.component_service().clone(),
            ctx.owned_agent_id.environment_id,
            lookup_component,
            ctx.owner_environment_identity().clone(),
            ctx.attribution.capture(),
            ctx.tail_work_tracker().activity(),
            ctx.outgoing_parent_invocation(),
            constructor,
        ))
    })?;
    let (send, receive) = tokio::sync::oneshot::channel();
    accessor.spawn(async move |accessor| {
        let task = async move {
            let _activity = activity;
            let result = async {
                let name = AgentTypeName(agent_type_name.clone());
                let mut constructor = Some(constructor);
                let prepared = async {
                    let (response, delivery) =
                        lookup_agent_type_access::<_, _, GolemRpcResolveAgentType, _, _>(
                            accessor,
                            invocation_id,
                            HostRequestGolemAgentGetAgentType {
                                agent_type_name: name.clone(),
                            },
                            move || {
                                let types = types.clone();
                                let name = name.clone();
                                async move {
                                    types
                                        .get(environment, component_id, revision, &name)
                                        .await
                                        .map_err(|error| error.to_string())
                                }
                            },
                            rpc_agent_type_response,
                        )
                        .await?;
                    delivery
                        .continue_with(async {
                            let Some(reference) = response.result.map_err(anyhow::Error::msg)?
                            else {
                                return Ok(Err(RpcError::RemoteAgentError(
                                    WitAgentError::InvalidType(agent_type_name.clone()),
                                )));
                            };
                            let component = components
                                .get_metadata(
                                    reference.implemented_by.component_id,
                                    Some(reference.implemented_by.component_revision),
                                )
                                .await?;
                            let remote = RemoteAgentType::from_reference(
                                reference,
                                &component,
                                &owner_environment,
                            )?;
                            let parameters = with_import_access(accessor, |mut access| {
                                schema_value_tree_to_typed_constructor_parameters(
                                    constructor.take().expect("constructor is consumed once"),
                                    &remote.agent_type,
                                    access.get(),
                                )
                            });
                            let parameters = match parameters {
                                Ok(parameters) => parameters,
                                Err(error) => {
                                    return Ok(Err(RpcError::RemoteAgentError(
                                        WitAgentError::InvalidInput(format!(
                                            "Invalid constructor input: {error}"
                                        )),
                                    )));
                                }
                            };
                            let key = match ParsedAgentKey::try_new(
                                AgentTypeName(agent_type_name),
                                parameters,
                            ) {
                                Ok(key) => key,
                                Err(error) => {
                                    return Ok(Err(RpcError::RemoteAgentError(
                                        WitAgentError::InvalidInput(error),
                                    )));
                                }
                            };
                            Ok::<_, anyhow::Error>(Ok((remote, key)))
                        })
                        .await
                }
                .await;
                if let Some(constructor) = constructor {
                    with_import_access(accessor, |mut access| {
                        discard_owned_rpc_input(constructor, access.get())
                    });
                }
                let (prepared, prelude_delivery) = prepared?;
                let (remote, constructor) = match prepared {
                    Ok(prepared) => prepared,
                    Err(error) => return Ok((Err(error), prelude_delivery)),
                };
                let component_id = remote.registered.implemented_by.component_id;
                let type_id = remote.registered.type_id;
                let (remote_agent_id, target) = if remote.registered.agent_type.mode
                    == AgentMode::Ephemeral
                {
                    let id = match AgentId::ephemeral_proxy(environment, type_id, &constructor) {
                        Ok(id) => id,
                        Err(error) => {
                            prelude_delivery.suppress();
                            return Err(anyhow::Error::msg(error));
                        }
                    };
                    (
                        id,
                        Either::Left(EphemeralRpcTarget {
                            type_id,
                            component_id,
                            constructor,
                        }),
                    )
                } else {
                    let target = match keyed_target(environment, type_id, component_id, constructor)
                    {
                        Ok(target) => target,
                        Err(error) => {
                            return Ok((
                                Err(RpcError::RemoteAgentError(WitAgentError::InvalidInput(
                                    error.to_string(),
                                ))),
                                prelude_delivery,
                            ));
                        }
                    };
                    (target.owned_agent_id.agent_id, Either::Right(target))
                };
                prelude_delivery.settle_host_internal()?;
                let (mut handle, span, recorded, ownership) =
                    super::start_rpc_binding_access::<_, _, GolemRpcWasmRpcUpsert>(
                        accessor,
                        invocation_id,
                        HostRequestGolemRpcCreate { remote_agent_id },
                        &remote_agent_id,
                        matches!(target, Either::Right(_)),
                    )
                    .await?;
                if recorded.remote_agent_id != remote_agent_id {
                    return Err(handle.trap(WorkerExecutorError::unexpected_oplog_entry(
                        handle.start_index(),
                        format!("RPC connection to {}", recorded.remote_agent_id),
                        format!("RPC connection to {remote_agent_id}"),
                    )));
                }
                let creation_index = with_import_access(accessor, |mut access| {
                    (!access.get().state.snapshotting_mode).then(|| handle.start_index())
                });
                let (live, replayed) = if handle.is_live() {
                    (Some(handle), None)
                } else {
                    match handle
                        .replay_access_deferred(accessor, accessor.getter())
                        .await?
                    {
                        DeferredCallReplayOutcome::Replayed(response, delivery) => {
                            (None, Some((response, delivery)))
                        }
                        DeferredCallReplayOutcome::Incomplete(live) => (Some(live), None),
                    }
                };
                let (ephemeral, response, delivery, activation) = match target {
                    Either::Left(ephemeral) => {
                        let (response, delivery) = match replayed {
                            Some(recorded) => recorded,
                            None => {
                                live.expect("live binding")
                                    .complete_access_deferred(
                                        accessor,
                                        accessor.getter(),
                                        HostResponseGolemRpcCreate {
                                            result: Ok(AgentFingerprint(uuid::Uuid::nil())),
                                            target_environment_id: environment,
                                        },
                                    )
                                    .await?
                            }
                        };
                        (
                            Some(ephemeral),
                            response,
                            delivery,
                            WasmRpcTargetActivation::DeferredEphemeral {
                                env: vec![],
                                config: vec![],
                            },
                        )
                    }
                    Either::Right(target) => {
                        if let Some((response, delivery)) = replayed {
                            let fingerprint = match response.result {
                                Ok(fingerprint) => fingerprint,
                                Err(error) => {
                                    let error = with_import_access(accessor, |mut access| {
                                        InternalRpcError::from(error).into_wit(access.get())
                                    });
                                    return Ok((Err(error), delivery));
                                }
                            };
                            (
                                None,
                                response,
                                delivery,
                                WasmRpcTargetActivation::ReplayPending {
                                    target_fingerprint: fingerprint,
                                    env: vec![],
                                    config: vec![],
                                },
                            )
                        } else {
                            let mut handle = live.expect("live binding");
                            let (
                                rpc,
                                created_by,
                                caller_id,
                                caller,
                                ancestors,
                                _held,
                                stack,
                                key,
                                interrupt,
                            ) = with_import_access(accessor, |mut access| {
                                let ctx = access.get();
                                (
                                    ctx.rpc(),
                                    ctx.created_by(),
                                    *ctx.agent_id(),
                                    ctx.outgoing_caller(),
                                    ctx.outgoing_ancestors(),
                                    // The calling invocation waits in `upsert` until the target's
                                    // constructor ends, so a call back from the constructor is
                                    // refused with `reentrant-call` instead of being queued
                                    // behind the invocation that waits for it.
                                    ctx.current_invocation_id().map(|invocation| {
                                        ctx.public_state
                                            .worker()
                                            .resident_work()
                                            .hold(invocation.id())
                                    }),
                                    ctx.clone_as_inherited_stack(span.span_id()),
                                    handle
                                        .idempotency_key_position(ctx)
                                        .derive(handle.start_index()),
                                    ctx.create_interrupt_signal(),
                                )
                            });
                            let caller = caller.map_err(|error| handle.trap(error))?;
                            let auth_ctx = handle.agent_auth_ctx().clone();
                            let mut owner = remote.owner.clone();
                            let AgentOwnerPattern::Agent { agent, .. } = &mut owner else {
                                return Err(handle.trap(WorkerExecutorError::runtime(
                                    "invalid RPC resource owner pattern",
                                )));
                            };
                            *agent = AgentOwnerLeafPattern::agent(
                                remote_agent_id,
                                Some(remote.agent_type.type_name.clone()),
                            );
                            let creation = async {
                                auth_ctx
                                    .authorize_permission(
                                        &crate::durable_host::authorization::targets::agent_target(
                                            owner,
                                            AgentVerb::Invoke,
                                            AgentResourcePattern::Any,
                                        ),
                                    )
                                    .map_err(|error| {
                                        WorkerExecutorError::permission_denied(error.to_string())
                                    })?;
                                rpc.create_and_initialize(
                                    target,
                                    false,
                                    created_by,
                                    &caller_id,
                                    &[],
                                    stack,
                                    &caller,
                                    &ancestors,
                                    &parent_invocation,
                                    vec![],
                                    &auth_ctx,
                                    key,
                                )
                                .await
                            };
                            tokio::pin!(creation);
                            let result =
                                match futures::future::select(creation, interrupt.map(Error::from))
                                    .await
                                {
                                    Either::Left((result, _)) => result,
                                    Either::Right((error, _)) => return Err(handle.trap(error)),
                                };
                            let demand = match result {
                                Ok(demand) => demand,
                                Err(
                                    error @ (WorkerExecutorError::AgentCreationFailed { .. }
                                    | WorkerExecutorError::PermissionDenied { .. }
                                    | WorkerExecutorError::AgentNotFound { .. }
                                    | WorkerExecutorError::AgentKeyCollision { .. }
                                    | WorkerExecutorError::InvalidRequest { .. }),
                                ) => {
                                    let error = InternalRpcError::from(error);
                                    let finished = super::rpc_span_finished::<()>(
                                        span.span_id(),
                                        &Err(error.clone()),
                                    );
                                    let (_, delivery) = handle
                                        .complete_access_deferred_with_span(
                                            accessor,
                                            accessor.getter(),
                                            HostResponseGolemRpcCreate {
                                                result: Err(error.clone().into()),
                                                target_environment_id: environment,
                                            },
                                            finished,
                                        )
                                        .await?;
                                    let error = with_import_access(accessor, |mut access| {
                                        error.into_wit(access.get())
                                    });
                                    return Ok((Err(error), delivery));
                                }
                                Err(error) => return Err(handle.trap(error)),
                            };
                            let fingerprint = demand.fingerprint();
                            let (response, delivery) = handle
                                .complete_access_deferred(
                                    accessor,
                                    accessor.getter(),
                                    HostResponseGolemRpcCreate {
                                        result: Ok(fingerprint),
                                        target_environment_id: environment,
                                    },
                                )
                                .await?;
                            (
                                None,
                                response,
                                delivery,
                                WasmRpcTargetActivation::Activated {
                                    target_fingerprint: fingerprint,
                                    demand,
                                    env: vec![],
                                    config: vec![],
                                },
                            )
                        }
                    }
                };
                let mut payload = remote.client_payload(
                    OwnedAgentId::new(response.target_environment_id, &remote_agent_id),
                    span.span_id().clone(),
                    creation_index,
                    activation,
                );
                payload.ephemeral = ephemeral;
                Ok::<_, anyhow::Error>((Ok(PreparedRpcBinding { payload, ownership }), delivery))
            }
            .await;
            match send.send(result) {
                Ok(()) | Err(Ok(_)) => Ok(()),
                Err(Err(error)) => Err(wasmtime::Error::from_anyhow(error)),
            }
        };
        captured.run(task).await
    })?;
    let (binding, delivery) = receive.await.map_err(|_| {
        WorkerExecutorError::runtime("upsert continuation ended without a result")
    })??;
    match binding {
        Ok(binding) => binding.deliver(accessor, delivery).await.map(Ok),
        Err(error) => {
            delivery.deliver_at_accessor_terminal(accessor).await?;
            Ok(Err(error))
        }
    }
}

pub(super) async fn get_by_id_access<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    agent_type_name: String,
    agent_id: core_wire::AgentId,
) -> anyhow::Result<Result<Resource<WasmRpcEntry>, RpcError>> {
    let invocation_id = access_invocation_id(accessor, accessor.getter())?;
    let agent_id = golem_component_host::agent::decode_agent_id(agent_id);
    let name = AgentTypeName(agent_type_name);
    let (workers, components, environment, owner_environment, captured, activity) =
        with_import_access(accessor, |mut access| {
            let ctx = access.get();
            ctx.check_rpc_admission("golem::rpc::wasm-rpc::get-by-id")?;
            Ok::<_, anyhow::Error>((
                ctx.state.worker_service.clone(),
                ctx.component_service().clone(),
                ctx.owned_agent_id.environment_id,
                ctx.owner_environment_identity().clone(),
                ctx.attribution.capture(),
                ctx.tail_work_tracker().activity(),
            ))
        })?;
    let (send, receive) = tokio::sync::oneshot::channel();
    accessor.spawn(async move |accessor| {
        let task = async move {
            let _activity = activity;
            let result = async {
                let request = HostRequestGolemRpcGetById {
                    remote_agent_id: agent_id,
                    agent_type_name: name.clone(),
                };
                let (mut handle, span, recorded, ownership) =
                    super::start_rpc_binding_access::<_, _, GolemRpcWasmRpcGetById>(
                        accessor,
                        invocation_id,
                        request.clone(),
                        &agent_id,
                        true,
                    )
                    .await?;
                if recorded != request {
                    return Err(handle.trap(WorkerExecutorError::unexpected_oplog_entry(
                        handle.start_index(),
                        format!("get-by-id {request:?}"),
                        format!("get-by-id {recorded:?}"),
                    )));
                }
                let start_index = handle.start_index();
                let creation_index = with_import_access(accessor, |mut access| {
                    (!access.get().state.snapshotting_mode).then_some(start_index)
                });
                let (response, delivery) = 'binding: {
                    if !handle.is_live() {
                        match handle
                            .replay_access_deferred(accessor, accessor.getter())
                            .await?
                        {
                            DeferredCallReplayOutcome::Replayed(response, delivery) => {
                                break 'binding (response, delivery);
                            }
                            DeferredCallReplayOutcome::Incomplete(live) => handle = live,
                        }
                    }
                    let auth_ctx = handle.agent_auth_ctx().clone();
                    let interrupt = with_import_access(accessor, |mut access| {
                        access.get().create_interrupt_signal()
                    });
                    let lookup = async {
                        let metadata = workers
                            .get(&OwnedAgentId::new(environment, &agent_id))
                            .await?
                            .filter(|metadata| {
                                metadata.initial_worker_metadata.agent_type_name.as_ref()
                                    == Some(&name)
                                    && metadata.initial_worker_metadata.environment_id
                                        == environment
                            })
                            .ok_or_else(|| WorkerExecutorError::worker_not_found(agent_id))?;
                        let initial = metadata.initial_worker_metadata;
                        let revision = metadata
                            .last_known_status
                            .ok_or_else(|| {
                                WorkerExecutorError::runtime(
                                    "Cannot resolve the existing agent's revision",
                                )
                            })?
                            .component_revision;
                        let component = components
                            .get_metadata(
                                initial.component_id.ok_or_else(|| {
                                    WorkerExecutorError::invalid_request(
                                        "agent binding requires a component",
                                    )
                                })?,
                                Some(revision),
                            )
                            .await?;
                        let agent_type = component
                            .metadata
                            .find_agent_type_by_name(&name)
                            .ok_or_else(|| WorkerExecutorError::worker_not_found(agent_id))?
                            .clone();
                        let type_id = agent_id
                            .type_id()
                            .ok_or_else(|| WorkerExecutorError::worker_not_found(agent_id))?;
                        let registered = RegisteredAgentType {
                            type_id,
                            agent_type,
                            implemented_by:
                                golem_common::model::agent::RegisteredAgentTypeImplementer {
                                    component_id: component.id,
                                    component_revision: component.revision,
                                    component_name: component.component_name.0.clone(),
                                    account_id: component.account_id,
                                    account_email: component.account_email.clone(),
                                },
                        };
                        let remote = RemoteAgentType::new(
                            registered.clone(),
                            &component,
                            &owner_environment,
                        )
                        .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
                        let mut owner = remote.owner;
                        if let AgentOwnerPattern::Agent { agent, .. } = &mut owner {
                            *agent = AgentOwnerLeafPattern::agent(agent_id, Some(name.clone()));
                        }
                        auth_ctx
                            .authorize_permission(
                                &crate::durable_host::authorization::targets::agent_target(
                                    owner,
                                    AgentVerb::Invoke,
                                    AgentResourcePattern::Any,
                                ),
                            )
                            .map_err(|error| {
                                WorkerExecutorError::permission_denied(error.to_string())
                            })?;
                        Ok::<_, WorkerExecutorError>((initial.fingerprint, registered))
                    };
                    tokio::pin!(lookup);
                    let result =
                        match futures::future::select(lookup, interrupt.map(Error::from)).await {
                            Either::Left((result, _)) => result,
                            Either::Right((error, _)) => return Err(handle.trap(error)),
                        };
                    let (result, agent_type) = match result {
                        Ok((fingerprint, registered)) => (
                            Ok((agent_id, fingerprint)),
                            Some(RpcAgentTypeReference::from(&registered)),
                        ),
                        Err(
                            error @ (WorkerExecutorError::AgentNotFound { .. }
                            | WorkerExecutorError::PermissionDenied { .. }),
                        ) => (Err(InternalRpcError::from(error)), None),
                        Err(error) => return Err(handle.trap(error)),
                    };
                    let finished = result.as_ref().err().map(|error| {
                        super::rpc_span_finished::<()>(span.span_id(), &Err(error.clone()))
                    });
                    let response = HostResponseGolemRpcCreated {
                        result: result.map_err(Into::into),
                        agent_type,
                        target_environment_id: environment,
                    };
                    match finished {
                        Some(finished) => {
                            handle
                                .complete_access_deferred_with_span(
                                    accessor,
                                    accessor.getter(),
                                    response,
                                    finished,
                                )
                                .await?
                        }
                        None => {
                            handle
                                .complete_access_deferred(accessor, accessor.getter(), response)
                                .await?
                        }
                    }
                };
                let (bound_id, fingerprint) = match response.result {
                    Ok(binding) => binding,
                    Err(error) => {
                        let error = with_import_access(accessor, |mut access| {
                            InternalRpcError::from(error).into_wit(access.get())
                        });
                        return Ok((Err(error), delivery));
                    }
                };
                let (remote, delivery) = delivery
                    .continue_with(async {
                        let Some(reference) = response.agent_type else {
                            return Err(anyhow::Error::from(
                                WorkerExecutorError::unexpected_oplog_entry(
                                    start_index,
                                    "get-by-id End with the recorded agent type",
                                    "get-by-id End without the recorded agent type",
                                ),
                            ));
                        };
                        let component = components
                            .get_metadata(
                                reference.implemented_by.component_id,
                                Some(reference.implemented_by.component_revision),
                            )
                            .await?;
                        RemoteAgentType::from_reference(reference, &component, &owner_environment)
                    })
                    .await?;
                let payload = remote.client_payload(
                    OwnedAgentId::new(response.target_environment_id, &bound_id),
                    span.span_id().clone(),
                    creation_index,
                    WasmRpcTargetActivation::ReplayPending {
                        target_fingerprint: fingerprint,
                        env: vec![],
                        config: vec![],
                    },
                );
                Ok::<_, anyhow::Error>((Ok(PreparedRpcBinding { payload, ownership }), delivery))
            }
            .await;
            match send.send(result) {
                Ok(()) | Err(Ok(_)) => Ok(()),
                Err(Err(error)) => Err(wasmtime::Error::from_anyhow(error)),
            }
        };
        captured.run(task).await
    })?;
    let (binding, delivery) = receive.await.map_err(|_| {
        WorkerExecutorError::runtime("get-by-id continuation ended without a result")
    })??;
    match binding {
        Ok(binding) => binding.deliver(accessor, delivery).await.map(Ok),
        Err(error) => {
            delivery.deliver_at_accessor_terminal(accessor).await?;
            Ok(Err(error))
        }
    }
}

pub(crate) async fn lookup_keyed_agent_id_access<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    agent_type_name: String,
    constructor: core_wire::SchemaValueTree,
) -> anyhow::Result<Result<Option<core_wire::AgentId>, RpcError>> {
    let invocation_id = access_invocation_id(accessor, accessor.getter())?;
    let (
        types,
        components,
        environment,
        (component_id, revision),
        owner_environment,
        captured,
        activity,
    ) = with_import_access(accessor, |mut access| {
        let ctx = access.get();
        anyhow::Ok((
            ctx.agent_types_service().clone(),
            ctx.component_service().clone(),
            ctx.owned_agent_id.environment_id,
            ctx.agent_type_lookup_component()?,
            ctx.owner_environment_identity().clone(),
            ctx.attribution.capture(),
            ctx.tail_work_tracker().activity(),
        ))
    })?;
    let (send, receive) = tokio::sync::oneshot::channel();
    accessor.spawn(async move |accessor| {
        captured
            .run(async move {
                let _activity = activity;
                let result = async {
                    let authority = match capture_live_agent_authority_access(
                        accessor,
                        accessor.getter(),
                        |ctx| {
                            (
                                ctx.agent_auth_ctx(),
                                ctx.operator_authorizes_current_invocation(),
                            )
                        },
                    )
                    .await
                    {
                        Ok(authority) => authority,
                        Err(error) => {
                            accessor.with(|mut access| {
                                discard_owned_rpc_input(constructor, access.get())
                            });
                            return Err(error.into());
                        }
                    };
                    let name = AgentTypeName(agent_type_name.clone());
                    let mut constructor = Some(constructor);
                    let prepared = async {
                        let (response, delivery) =
                            lookup_agent_type_access::<_, _, GolemRpcResolveAgentType, _, _>(
                                accessor,
                                invocation_id,
                                HostRequestGolemAgentGetAgentType {
                                    agent_type_name: name.clone(),
                                },
                                move || {
                                    let types = types.clone();
                                    let name = name.clone();
                                    async move {
                                        types
                                            .get(environment, component_id, revision, &name)
                                            .await
                                            .map_err(|error| error.to_string())
                                    }
                                },
                                rpc_agent_type_response,
                            )
                            .await?;
                        delivery
                            .continue_with(async {
                                let Some(reference) =
                                    response.result.map_err(anyhow::Error::msg)?
                                else {
                                    return Ok(Err(RpcError::RemoteAgentError(
                                        WitAgentError::InvalidType(agent_type_name.clone()),
                                    )));
                                };
                                let component = components
                                    .get_metadata(
                                        reference.implemented_by.component_id,
                                        Some(reference.implemented_by.component_revision),
                                    )
                                    .await?;
                                let remote = RemoteAgentType::from_reference(
                                    reference,
                                    &component,
                                    &owner_environment,
                                )?;
                                let parameters = accessor.with(|mut access| {
                                    schema_value_tree_to_typed_constructor_parameters(
                                        constructor.take().expect("constructor is consumed once"),
                                        &remote.agent_type,
                                        access.get(),
                                    )
                                });
                                let parameters = match parameters {
                                    Ok(parameters) => parameters,
                                    Err(error) => {
                                        return Ok(Err(RpcError::RemoteAgentError(
                                            WitAgentError::InvalidInput(format!(
                                                "Invalid constructor input: {error}"
                                            )),
                                        )));
                                    }
                                };
                                if remote.registered.agent_type.mode == AgentMode::Ephemeral {
                                    return Ok(Ok(None));
                                }
                                let invalid = |error| {
                                    RpcError::RemoteAgentError(WitAgentError::InvalidInput(error))
                                };
                                let target = ParsedAgentKey::try_new(
                                    AgentTypeName(agent_type_name),
                                    parameters,
                                )
                                .map_err(invalid)
                                .and_then(|constructor| {
                                    keyed_target(
                                        environment,
                                        remote.registered.type_id,
                                        remote.registered.implemented_by.component_id,
                                        constructor,
                                    )
                                    .map_err(|error| invalid(error.to_string()))
                                });
                                Ok::<_, anyhow::Error>(target.map(Some))
                            })
                            .await
                    }
                    .await;
                    if let Some(constructor) = constructor {
                        accessor
                            .with(|mut access| discard_owned_rpc_input(constructor, access.get()));
                    }
                    let (target, prelude_delivery) = prepared?;
                    let target = match target {
                        Ok(Some(target)) => target,
                        early => return Ok((early.map(|_| None), prelude_delivery)),
                    };
                    prelude_delivery.settle_host_internal()?;
                    let agent_id = target.owned_agent_id.agent_id;
                    let mut handle = DurableCallSession::<
                            GolemAgentLookupAgentId,
                            NotCancellable,
                        >::start_access_with_options(
                            accessor,
                            accessor.getter(),
                            DurableFunctionType::ReadRemote,
                            AccessClaimOptions {
                                invocation_id,
                                ..Default::default()
                            },
                            HostRequestGolemApiAgentId { agent_id },
                        )
                        .await?;
                    if !handle.is_live() {
                        match handle
                            .replay_access_deferred(accessor, accessor.getter())
                            .await?
                        {
                            DeferredCallReplayOutcome::Replayed(response, delivery) => {
                                return Ok((
                                    accessor
                                        .with(|mut access| lookup_response(response, access.get())),
                                    delivery,
                                ));
                            }
                            DeferredCallReplayOutcome::Incomplete(live) => handle = live,
                        }
                    }
                    let authority = match authority {
                        Some(authority) => Some(authority),
                        None if accessor.with(|mut access| {
                            let ctx = access.get();
                            ctx.state.durability_is_suppressed() && !ctx.state.is_live()
                        }) =>
                        {
                            None
                        }
                        None => Some(
                            capture_live_agent_authority_access(
                                accessor,
                                accessor.getter(),
                                |ctx| {
                                    (
                                        ctx.agent_auth_ctx(),
                                        ctx.operator_authorizes_current_invocation(),
                                    )
                                },
                            )
                            .await?
                            .expect("incomplete lookup repair runs live"),
                        ),
                    };
                    let lookup = async {
                        let mut ctx = AccessorContext::new(accessor, accessor.getter());
                        let owner = resolve_agent_owner(&mut ctx, &agent_id).await?;
                        let allowed = owner.is_some_and(|owner| {
                            authority
                                .as_ref()
                                .is_none_or(|(authority, operator_authorized)| {
                                    *operator_authorized
                                        || authority
                                            .authorize_permission(&agent_worker_target(
                                                owner,
                                                AgentVerb::View,
                                                AgentResourcePattern::Empty,
                                            ))
                                            .is_ok()
                                })
                        });
                        if !allowed {
                            return Ok(Err(SerializableRpcError::Denied {
                                details: format!(
                                    "Not allowed to {:?} agent {agent_id}",
                                    AgentVerb::View
                                ),
                            }));
                        }
                        let workers =
                            accessor.with(|mut access| access.get().state.worker_service.clone());
                        let Some(metadata) = workers.get(&target.owned_agent_id).await? else {
                            return Ok(Ok(None));
                        };
                        let requested_key = target
                            .new_owner
                            .as_ref()
                            .and_then(|owner| owner.canonical_key(AgentMode::Durable));
                        if metadata.initial_worker_metadata.canonical_key == requested_key {
                            Ok(Ok(Some(agent_id)))
                        } else {
                            Err(WorkerExecutorError::AgentKeyCollision {
                                agent_id,
                                requested_key: requested_key.unwrap_or_default(),
                            })
                        }
                    }
                    .await;
                    let result = lookup.unwrap_or_else(|error| {
                        Err(SerializableRpcError::from(InternalRpcError::from(error)))
                    });
                    let (response, delivery) = handle
                        .complete_access_deferred(
                            accessor,
                            accessor.getter(),
                            HostResponseGolemAgentLookupAgentId { result },
                        )
                        .await?;
                    Ok::<_, anyhow::Error>((
                        accessor.with(|mut access| lookup_response(response, access.get())),
                        delivery,
                    ))
                }
                .await;
                match send.send(result) {
                    Ok(()) | Err(Ok(_)) => Ok(()),
                    Err(Err(error)) => Err(wasmtime::Error::from_anyhow(error)),
                }
            })
            .await
    })?;
    let (result, delivery): (_, CompletionDelivery) = receive.await.map_err(|_| {
        WorkerExecutorError::runtime("agent-ID lookup continuation ended without a result")
    })??;
    delivery.deliver_at_accessor_terminal(accessor).await?;
    Ok(result)
}

fn lookup_response<Ctx: WorkerCtx>(
    response: HostResponseGolemAgentLookupAgentId,
    ctx: &mut DurableWorkerCtx<Ctx>,
) -> Result<Option<core_wire::AgentId>, RpcError> {
    response
        .result
        .map(|id| id.map(golem_component_host::agent::encode_agent_id))
        .map_err(|error| InternalRpcError::from(error).into_wit(ctx))
}

impl RemoteAgentType {
    pub(super) fn from_reference(
        reference: RpcAgentTypeReference,
        remote_component: &Component,
        owner_environment: &golem_common::model::environment::EnvironmentIdentity,
    ) -> anyhow::Result<Self> {
        let agent_type = remote_component
            .metadata
            .find_agent_type_by_name(&reference.agent_type_name)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Recorded RPC agent type '{}' is missing from component {} revision {}",
                    reference.agent_type_name,
                    reference.implemented_by.component_id,
                    reference.implemented_by.component_revision,
                )
            })?;
        Self::new(
            RegisteredAgentType {
                type_id: reference.type_id,
                agent_type,
                implemented_by: reference.implemented_by,
            },
            remote_component,
            owner_environment,
        )
    }

    /// `remote_component` is the revision of the implementing component that the registered
    /// type names; `owner_environment` is the caller's authoritative environment.
    pub fn new(
        registered: RegisteredAgentType,
        remote_component: &Component,
        owner_environment: &golem_common::model::environment::EnvironmentIdentity,
    ) -> anyhow::Result<Self> {
        let method_streams = Arc::new(
            registered
                .agent_type
                .methods
                .iter()
                .map(|method| {
                    remote_component
                        .metadata
                        .agent_method_stream_metadata(
                            &registered.agent_type.type_name,
                            &method.name,
                        )
                        .map(|metadata| (method.name.clone(), metadata.uses_streams()))
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "Streaming classification for remote agent method '{}' is missing",
                                method.name
                            )
                        })
                })
                .collect::<anyhow::Result<BTreeMap<_, _>>>()?,
        );
        let owner = AgentOwnerPattern::Agent {
            account: owner_environment.account_email.clone(),
            application: owner_environment.application_name.clone(),
            environment: owner_environment.environment_name.clone(),
            component: ComponentName(registered.implemented_by.component_name.clone()),
            agent: AgentOwnerLeafPattern::AgentTypeWildcard(
                registered.agent_type.type_name.clone(),
            ),
        };
        Ok(Self {
            agent_type: Arc::new(registered.agent_type.clone()),
            registered,
            method_streams,
            owner,
        })
    }

    /// The payload of a client that addresses the durable agent `remote_agent_id` of this type.
    pub fn client_payload(
        self,
        remote_agent_id: OwnedAgentId,
        span_id: SpanId,
        creation_index: Option<OplogIndex>,
        target_activation: WasmRpcTargetActivation,
    ) -> WasmRpcEntryPayload {
        WasmRpcEntryPayload {
            remote_agent_id,
            ephemeral: None,
            span_id,
            creation_index,
            target_activation,
            remote_agent_type: self.agent_type,
            remote_component_id: self.registered.implemented_by.component_id,
            remote_method_streams: self.method_streams,
            remote_owner: self.owner,
        }
    }
}

impl<Ctx: WorkerCtx> HostWasmRpc for DurableWorkerCtx<Ctx> {
    async fn drop(&mut self, rep: Resource<WasmRpcEntry>) -> anyhow::Result<()> {
        let payload = self.table().delete(rep)?.payload;
        record_released_resource_span(self, payload.creation_index, &payload.span_id).await?;
        finish_span_in_memory(self, &payload.span_id)?;
        Ok(())
    }
}

impl<Ctx: WorkerCtx> DurableWorkerCtx<Ctx> {
    pub fn record_outbound_rpc_call(&mut self) -> anyhow::Result<()> {
        if self.state.is_live() {
            self.state
                .check_and_increment_rpc_call_count()
                .map_err(wasmtime::Error::from)?;
            self.record_monthly_rpc_call()?;
        }
        Ok(())
    }
}
