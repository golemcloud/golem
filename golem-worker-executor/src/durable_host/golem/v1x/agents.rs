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

use super::{
    AGENT_OPERATION_PERMISSION_DENIED, AgentOwnerResolver, PermissionTargets,
    agent_operation_check, agent_operation_error, live_denial, retained_access,
};
use crate::durable_host::DurabilityHost;
use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::attribution::with_import_access;
use crate::durable_host::call_coordinator::authorize_live_permissions_at_serialized_initiation;
use crate::durable_host::concurrent::initiation::InlineInitiationAccess;
use crate::durable_host::concurrent::{
    AccessClaimOptions, AccessorContext, DeferredCallReplayOutcome, DurableCallSession,
    NotCancellable, access_invocation_id,
};
use crate::durable_host::runtime_image::resources::PushResource;
use crate::preview2::golem_api_1_x;
use crate::preview2::golem_api_1_x::host::AgentAnyFilter;
use crate::preview2::golem_api_1_x::host::GetAgents;
use crate::preview2::golem_api_1_x::host::HostGetAgents;
use crate::preview2::golem_api_1_x::host::HostGetAgentsWithStore;
use crate::workerctx::WorkerCtx;
use anyhow::anyhow;
use golem_common::model::ScanCursor;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::oplog::DeniablePair;
use golem_common::model::oplog::DurableFunctionType;
use golem_common::model::oplog::HostRequestGolemApiGetAgents;
use golem_common::model::oplog::HostResponseGolemApiAgents;
use golem_common::model::oplog::host_functions::GolemApiGetAgents;
use golem_common::model::oplog::types::AgentMetadataForGuests;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::sync::Arc;
use wasmtime::component::{Accessor, HasSelf, Resource};
use wasmtime_wasi::IoView;

impl<Ctx: WorkerCtx> HostGetAgents for DurableWorkerCtx<Ctx> {
    async fn new(
        &mut self,
        agent_type_name: String,
        filter: Option<AgentAnyFilter>,
        precise: bool,
    ) -> anyhow::Result<Resource<GetAgents>> {
        self.observe_function_call("golem::api::get-workers", "new");
        let entry = GetAgentsEntry::new(
            AgentTypeName(agent_type_name),
            filter
                .map(|f| f.try_into())
                .transpose()
                .map_err(|e: String| anyhow!(e))?,
            precise,
        );
        let resource = self.as_wasi_view().table().push_resource(entry)?;
        Ok(resource)
    }

    async fn drop(&mut self, rep: Resource<GetAgents>) -> anyhow::Result<()> {
        self.observe_function_call("golem::api::get-workers", "drop");
        self.as_wasi_view().table().delete::<GetAgentsEntry>(rep)?;
        Ok(())
    }
}

impl<U: Send + 'static, Ctx: WorkerCtx> HostGetAgentsWithStore<U>
    for HasSelf<DurableWorkerCtx<Ctx>>
{
    /// Reads the next page of agents. Pages of one resource are read one at a time, so two
    /// guest tasks reading the same resource never read the same page. The type lookup of the
    /// permission check and the page read run in a Store task, so sibling guest tasks progress
    /// meanwhile; both race the agent's interrupt signal.
    async fn get_next(
        accessor: &Accessor<U, Self>,
        self_: Resource<GetAgents>,
    ) -> anyhow::Result<
        Result<
            Option<Vec<golem_api_1_x::host::AgentMetadata>>,
            golem_api_1_x::host::AgentOperationError,
        >,
    > {
        let invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let (
            agent_type_name,
            filter,
            count,
            precise,
            next_cursor,
            resolver,
            lookup_interrupt,
            interrupt,
        ) = with_import_access(accessor, |mut access| {
            let ctx = access.get();
            ctx.observe_function_call("golem::api::get-workers", "get-next");
            let mut view = ctx.as_wasi_view();
            let entry = view.table().get::<GetAgentsEntry>(&self_)?;
            let fields = (
                entry.agent_type_name.clone(),
                entry.filter.clone(),
                entry.count,
                entry.precise,
                entry.next_cursor.clone(),
            );
            Ok::<_, anyhow::Error>((
                fields.0,
                fields.1,
                fields.2,
                fields.3,
                fields.4,
                AgentOwnerResolver::capture(ctx),
                ctx.create_interrupt_signal(),
                ctx.create_interrupt_signal(),
            ))
        })?;
        let next_cursor = next_cursor.lock_owned().await;
        let Some(cursor) = next_cursor.clone() else {
            return Ok(Ok(None));
        };
        let (response, delivery) = retained_access(accessor, "agent page read", move |accessor| {
            Box::pin(async move {
                let enumeration = resolver.deps.worker_enumeration_service.clone();
                let environment_id = resolver.environment_id;
                let resolved_at_start = Arc::new(std::sync::Mutex::new(None));
                let targets = {
                    let resolver = resolver.clone();
                    let agent_type_name = agent_type_name.clone();
                    let resolved_at_start = resolved_at_start.clone();
                    PermissionTargets::deferred(async move {
                        let resolved = tokio::select! {
                            kind = lookup_interrupt => return Err(WorkerExecutorError::from(kind)),
                            resolved = resolver.agent_type_view(&agent_type_name) => resolved?,
                        };
                        let targets = resolved
                            .iter()
                            .map(|(_, target)| target.clone())
                            .collect();
                        *resolved_at_start.lock().unwrap() =
                            Some(resolved.map(|(registered, _)| registered));
                        Ok(Ok(targets))
                    })
                };
                let (check, decision) = agent_operation_check(targets);
                let request = HostRequestGolemApiGetAgents {
                    agent_type_name: agent_type_name.clone(),
                };
                let mut handle = DurableCallSession::<GolemApiGetAgents, NotCancellable>::start_access_with_options(
                    accessor,
                    accessor.getter(),
                    DurableFunctionType::ReadRemote,
                    AccessClaimOptions {
                        invocation_id,
                        permission_check: Some(check),
                        ..Default::default()
                    },
                    request.clone(),
                )
                .await?;
                let denial = live_denial(decision).await?;
                if !handle.is_live() {
                    match handle
                        .replay_access_deferred(accessor, accessor.getter())
                        .await?
                    {
                        DeferredCallReplayOutcome::Replayed(response, delivery) => {
                            return Ok((response, delivery));
                        }
                        DeferredCallReplayOutcome::Incomplete(live) => handle = live,
                    }
                }
                let response = 'response: {
                    if let Some(denial) = denial {
                        break 'response GolemApiGetAgents::denied(&request, &denial);
                    }
                    let resolved_at_start = resolved_at_start.lock().unwrap().take();
                    let mut interrupt = interrupt;
                    let registered = match resolved_at_start {
                        Some(resolved) => resolved,
                        None => {
                            // A repaired call resolves the type only now, so the check that a
                            // live call runs before its Start runs here. In snapshotting mode
                            // the call resolves as live and records nothing while the Store
                            // still replays; replay must not decide a check for it.
                            let unchecked = with_import_access(accessor, |mut access| {
                                let ctx = access.get();
                                ctx.state.durability_is_suppressed() && !ctx.state.is_live()
                            });
                            let resolved = tokio::select! {
                                kind = &mut interrupt => {
                                    return Err(handle.trap(anyhow::Error::from(kind)));
                                }
                                resolved = resolver.agent_type_view(&agent_type_name) => resolved,
                            };
                            match resolved.map_err(|error| handle.trap(error))? {
                                Some((registered, _)) if unchecked => Some(registered),
                                Some((registered, target)) => {
                                    let authorized = authorize_live_permissions_at_serialized_initiation(
                                        &mut InlineInitiationAccess::new(&mut AccessorContext::new(
                                            accessor,
                                            accessor.getter(),
                                        )),
                                        &[target],
                                    )
                                    .await
                                    .map_err(|error| handle.trap(error))?;
                                    if authorized.is_err() {
                                        break 'response HostResponseGolemApiAgents {
                                            result: Err(AGENT_OPERATION_PERMISSION_DENIED.to_string()),
                                        };
                                    }
                                    Some(registered)
                                }
                                None => None,
                            }
                        }
                    };
                    let Some(registered) = registered else {
                        break 'response HostResponseGolemApiAgents {
                            result: Err(format!("Agent type {agent_type_name} is not deployed")),
                        };
                    };
                    let page = tokio::select! {
                        kind = &mut interrupt => {
                            return Err(handle.trap(anyhow::Error::from(kind)));
                        }
                        page = enumeration.get(
                            &environment_id,
                            registered.type_id,
                            filter,
                            cursor,
                            count,
                            precise,
                            None,
                        ) => page,
                    };
                    HostResponseGolemApiAgents {
                        result: page
                            .map(|listing| {
                                (
                                    listing.cursor,
                                    listing
                                        .agents
                                        .into_iter()
                                        .map(AgentMetadataForGuests::from)
                                        .collect(),
                                )
                            })
                            .map_err(|error| error.to_string()),
                    }
                };
                Ok(handle
                    .complete_access_deferred(accessor, accessor.getter(), response)
                    .await?)
            })
        })
        .await?;
        // The page moves the cursor only when the guest receives it, live or at its recorded
        // `CompletionDelivered` on replay. The read holds the cursor until then, so a sibling
        // read cannot pass a page that the guest discards.
        let delivered_cursor = response
            .result
            .as_ref()
            .ok()
            .map(|(cursor, _)| cursor.clone());
        let mut next_cursor = next_cursor;
        delivery
            .deliver_at_accessor_terminal_with_delivered(
                accessor,
                Box::new(move |_| {
                    if let Some(cursor) = delivered_cursor {
                        *next_cursor = cursor;
                    }
                }),
            )
            .await?;
        match response.result {
            Ok((_, agents)) => Ok(Ok(Some(agents.into_iter().map(Into::into).collect()))),
            Err(error) => Ok(Err(agent_operation_error(error))),
        }
    }
}

pub struct GetAgentsEntry {
    pub(crate) agent_type_name: AgentTypeName,
    pub(crate) filter: Option<golem_common::model::AgentFilter>,
    pub(crate) precise: bool,
    pub(crate) count: u64,
    /// The cursor of the next page, `None` after the last page. A page read holds it until the
    /// page is delivered, so the pages of one resource are read one at a time.
    pub(crate) next_cursor: Arc<tokio::sync::Mutex<Option<ScanCursor>>>,
}

impl GetAgentsEntry {
    pub fn new(
        agent_type_name: AgentTypeName,
        filter: Option<golem_common::model::AgentFilter>,
        precise: bool,
    ) -> Self {
        Self {
            agent_type_name,
            filter,
            precise,
            count: 50,
            next_cursor: Arc::new(tokio::sync::Mutex::new(Some(ScanCursor::default()))),
        }
    }
}
