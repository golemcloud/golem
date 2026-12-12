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

use super::decisions::record_card_decision_access;
use super::handles::{
    HandleCard, handle_card, invalid_handle_permission_error, resolve_permission_card_access,
};
use super::{
    CardResourcePattern, CardVerb, DurabilityHost, DurableWorkerCtx,
    GolemPermissionsInspectDecision, PermissionCardHandleRep, ResolvedPermissionCard, Resource,
    WorkerCtx, card_view, ensure_card_permission, parse_pattern_grant, permission_class_metadata,
    permissions_inspect, permissions_kernel, permissions_types, worker_error_to_permission_error,
};
use crate::durable_host::attribution::with_import_access;
use crate::durable_host::call_coordinator::with_agent_authority_at_boundary_initiation;
use crate::durable_host::concurrent::initiation::InlineInitiationAccess;
use crate::durable_host::concurrent::{AccessorContext, access_invocation_id};
use crate::durable_host::golem::v1x::retained_access;
use wasmtime::component::{Accessor, HasSelf};

impl<Ctx: WorkerCtx> permissions_inspect::Host for DurableWorkerCtx<Ctx> {}

impl<U: Send + 'static, Ctx: WorkerCtx> permissions_inspect::HostWithStore<U>
    for HasSelf<DurableWorkerCtx<Ctx>>
{
    /// Decides in a recorded call whether the caller may inspect cards, then resolves the handle.
    /// A denied decision, a scope card and an invalid handle end the operation at the decision; a
    /// persistent card settles the decision without a guest observation and ends the operation
    /// at its `card-liveness` call.
    async fn inspect_card(
        accessor: &Accessor<U, Self>,
        c: Resource<PermissionCardHandleRep>,
    ) -> anyhow::Result<Result<permissions_types::CardView, permissions_types::PermissionError>>
    {
        let (card, invocation_id) = with_import_access(accessor, |mut access| {
            let ctx = access.get();
            DurabilityHost::observe_function_call(
                ctx,
                "golem::permissions::inspect",
                "inspect-card",
            );
            (
                handle_card(ctx, &c),
                ctx.attribution
                    .resolve()
                    .and_then(|key| key.invocation_id()),
            )
        });
        let card_ids = match &card {
            Ok(HandleCard::Scope(card)) => vec![card.scope_card_id.0],
            Ok(HandleCard::Persistent { snapshot, .. }) => vec![snapshot.card_id],
            Err(_) => Vec::new(),
        };
        let call_invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let (result, delivery) =
            retained_access(accessor, "permission-card inspection", move |accessor| {
                Box::pin(async move {
                    let (decided, delivery) = record_card_decision_access::<
                        _,
                        _,
                        GolemPermissionsInspectDecision,
                        (),
                        _,
                    >(
                        accessor,
                        call_invocation_id,
                        invocation_id,
                        card_ids,
                        |accessor| {
                            Box::pin(async move {
                                let mut context = AccessorContext::new(accessor, accessor.getter());
                                Ok(with_agent_authority_at_boundary_initiation(
                                    &mut InlineInitiationAccess::new(&mut context),
                                    |ctx| {
                                        ensure_card_permission(
                                            ctx,
                                            CardVerb::Inspect,
                                            CardResourcePattern::Any,
                                        )
                                    },
                                )
                                .await
                                .map_err(worker_error_to_permission_error)
                                .and_then(|authorized| authorized))
                            })
                        },
                    )
                    .await?;
                    if let Err(error) = decided {
                        return Ok((Err(error), delivery));
                    }
                    let (snapshot, cached) = match card {
                        Err(error) => {
                            return Ok((Err(invalid_handle_permission_error(error)), delivery));
                        }
                        Ok(HandleCard::Scope(card)) => {
                            return Ok((card_view(&ResolvedPermissionCard::Scope(card)), delivery));
                        }
                        Ok(HandleCard::Persistent { snapshot, cached }) => (snapshot, cached),
                    };
                    delivery.settle_host_internal()?;
                    let (resolved, delivery) = resolve_permission_card_access(
                        accessor,
                        call_invocation_id,
                        snapshot,
                        cached,
                    )
                    .await?;
                    Ok((
                        resolved
                            .and_then(|card| card_view(&ResolvedPermissionCard::Persistent(card))),
                        delivery,
                    ))
                })
            })
            .await?;
        delivery
            .deliver_at_accessor_terminal_with_result(
                accessor,
                || Ok::<_, anyhow::Error>(result),
                Box::new(|_| {}),
            )
            .await
    }
}

impl<Ctx: WorkerCtx> permissions_kernel::Host for DurableWorkerCtx<Ctx> {
    async fn list_modules(&mut self) -> anyhow::Result<Vec<permissions_kernel::KernelModule>> {
        DurabilityHost::observe_function_call(
            self,
            "golem::permissions::kernel-introspection",
            "list-modules",
        );
        Ok(permission_class_metadata()
            .into_iter()
            .map(|metadata| permissions_kernel::KernelModule {
                class_name: metadata.class_name.to_string(),
                verbs: metadata
                    .verbs
                    .iter()
                    .map(|verb| (*verb).to_string())
                    .collect(),
            })
            .collect())
    }

    async fn validate_grant(
        &mut self,
        g: permissions_types::PatternGrant,
    ) -> anyhow::Result<Result<(), permissions_types::PermissionError>> {
        DurabilityHost::observe_function_call(
            self,
            "golem::permissions::kernel-introspection",
            "validate-grant",
        );
        Ok(parse_pattern_grant(&g).map(|_| ()))
    }
}
