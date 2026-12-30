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

//! Reuse of the results of read-only tool calls.
//!
//! Each layer of a middleware chain is its own recorded tool call, so each layer looks up and
//! stores its own result. The tool decides whether a result can be reused; middleware can only
//! shorten its life. A middleware layer whose author allows it to be skipped stores its result
//! only if every call that it made to the next layer had a reusable result, and its result
//! expires with the first of them.

use super::operation::OwnerToolOperation;
use super::{
    Arc, Caller, EnvOverlay, HasWorker, ModelTypedSchemaValue, Mutex, Tool,
    ToolInvocationDescriptor, ToolName, WorkerCtx, resolve_tool_command,
};
use crate::durable_host::DurableWorkerCtx;
use crate::worker::Worker;
use crate::worker::owner_wallet::OwnerWallet;
use crate::worker::read_only_cache::ResultCacheKey;
use crate::worker::tool_result_cache::{
    ToolResultCacheEntry, ToolResultCacheKey, ToolResultFreshness,
};
use golem_common::model::AgentId;
use golem_common::model::agent::OwnerKind;
use golem_common::model::card::RequestAuthority;
use golem_common::model::entity::{EntityInvocationPlan, EntityInvocationPlanLayer};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::payload::types::{
    RecordedToolResult, SerializableEntityBodyExecution, SerializableToolOperationTerminal,
};
use golem_common::schema::SchemaGraph;
use golem_common::schema::agent::contains_stream_in_graph;
use golem_common::schema::tool::CommandAnnotations;
use golem_schema::schema::host_managed::find_host_managed_type;
use std::time::Duration;
use tokio::time::Instant;

/// How a live tool call takes part in the reuse of results. A replayed call has the default, so
/// it never reads or fills the cache.
#[derive(Default)]
pub(crate) struct ToolCallCaching {
    /// The authority of the request. Middleware passes that of its own call on to the next layer.
    /// `None` when it is not known, as in a body that resumed after a restart: no result is then
    /// reused or stored.
    authority: Option<RequestAuthority>,
    reusable: Option<ReusableCall>,
    /// The middleware call that made this call to its next layer.
    calling_layer: Option<Arc<ToolCallCaching>>,
    next_layer_calls: Mutex<NextLayerCalls>,
}

struct ReusableCall {
    key: ResultCacheKey,
    /// The TTL that the called command declares in the definition that the called layer presents.
    ttl: Option<Duration>,
    is_middleware: bool,
}

/// The calls that a middleware body made to the next layer.
#[derive(Default)]
struct NextLayerCalls {
    started: u64,
    with_reusable_result: u64,
    /// The first expiry among the reusable results.
    expires_at: Option<Instant>,
}

impl NextLayerCalls {
    fn add_reusable(&mut self, expires_at: Option<Instant>) {
        self.with_reusable_result += 1;
        self.expires_at = first_expiry(self.expires_at, expires_at);
    }

    /// Whether the middleware called the next layer, and every call has a reusable result. A call
    /// that failed, was refused or still runs has none.
    fn all_reusable(&self) -> bool {
        self.started > 0 && self.started == self.with_reusable_result
    }
}

/// What the cache says about a call whose body is about to start.
pub(super) enum ToolResultLookup {
    Reused(Arc<ToolResultCacheEntry>),
    /// The result can be stored if the freshness is still the same after the body.
    Missing(ToolResultFreshness),
    NotCached,
}

/// A live tool call whose permission check passed.
pub(super) struct AuthorizedToolCall<'a> {
    pub plan: &'a EntityInvocationPlan,
    /// The called layer.
    pub position: u32,
    /// The definition that the called layer presents.
    pub definition: &'a Tool,
    pub tool_name: &'a ToolName,
    pub descriptor: &'a ToolInvocationDescriptor,
    pub input: &'a ModelTypedSchemaValue,
    pub env_overlay: &'a EnvOverlay,
    pub caller: &'a Caller,
}

impl AuthorizedToolCall<'_> {
    pub fn is_read_only(&self) -> bool {
        self.command_annotations()
            .is_some_and(|annotations| annotations.read_only)
    }

    fn command_annotations(&self) -> Option<CommandAnnotations> {
        let command =
            resolve_tool_command(self.definition, &self.descriptor.command_path, self.input)
                .ok()?;
        self.definition.commands.nodes[command.command_index]
            .body
            .as_ref()?
            .annotations
    }
}

/// Whose authority a tool call has.
pub(super) enum ToolCallAuthority {
    /// The code that runs in the Store makes the call.
    CallingCode,
    /// A client makes the call. The host of the tool admitted it with this authority.
    Client(Option<RequestAuthority>),
    /// Middleware calls its next layer.
    NextLayer(Option<Arc<ToolCallCaching>>),
}

impl ToolCallCaching {
    /// Registers a call that the middleware body of `layer` makes to its next layer, before
    /// anything can refuse it.
    pub(super) fn start_next_layer_call(
        layer: Option<&OwnerToolOperation>,
    ) -> Option<Arc<ToolCallCaching>> {
        let caching = layer?.context().caching.clone();
        caching.next_layer_calls.lock().unwrap().started += 1;
        Some(caching)
    }

    pub(super) fn of_call<Ctx: WorkerCtx>(
        ctx: &DurableWorkerCtx<Ctx>,
        call: AuthorizedToolCall<'_>,
        authority: ToolCallAuthority,
    ) -> Self {
        if !declares_ttl(wrapped_tool(&call)) {
            return Self::default();
        }
        let (authority, calling_layer) = match authority {
            ToolCallAuthority::CallingCode => (
                Some(
                    ctx.state
                        .authority()
                        .effective_surface()
                        .request_authority(),
                ),
                None,
            ),
            ToolCallAuthority::Client(authority) => (authority, None),
            ToolCallAuthority::NextLayer(layer) => {
                (layer.as_ref().and_then(|layer| layer.authority), layer)
            }
        };
        Self {
            authority,
            reusable: authority
                .filter(|_| !has_scope_card(ctx))
                .and_then(|authority| {
                    reusable_call(
                        ctx.owned_agent_id().environment_id,
                        files_of(ctx),
                        call,
                        authority,
                    )
                }),
            calling_layer,
            next_layer_calls: Mutex::default(),
        }
    }

    pub(super) async fn look_up<Ctx: WorkerCtx>(
        &self,
        worker: &Arc<Worker<Ctx>>,
        wallet: &Arc<OwnerWallet>,
    ) -> ToolResultLookup {
        let Some(call) = &self.reusable else {
            return ToolResultLookup::NotCached;
        };
        let Some(freshness) = worker.tool_result_freshness(wallet).await else {
            return ToolResultLookup::NotCached;
        };
        let key = ToolResultCacheKey {
            result: call.key.clone(),
            freshness,
        };
        match worker.tool_results().get(&key).await {
            Some(entry) => ToolResultLookup::Reused(entry),
            None => ToolResultLookup::Missing(freshness),
        }
    }

    /// Stores the recorded result of a body that started at `freshness`, if a later call can reuse
    /// it. Runs before the result is visible to the caller.
    pub(super) async fn store<Ctx: WorkerCtx>(
        &self,
        worker: &Arc<Worker<Ctx>>,
        wallet: &Arc<OwnerWallet>,
        freshness: ToolResultFreshness,
        terminal: &SerializableToolOperationTerminal,
    ) {
        let Some(call) = &self.reusable else {
            return;
        };
        let RecordedToolResult::Inline(Ok(result)) = &terminal.result else {
            return;
        };
        if terminal.body_execution != SerializableEntityBodyExecution::Executed
            || terminal.admission_refusal.is_some()
        {
            return;
        }
        let own_expiry = call.ttl.and_then(|ttl| Instant::now().checked_add(ttl));
        let expires_at = if call.is_middleware {
            let next = self.next_layer_calls.lock().unwrap();
            if !next.all_reusable() {
                return;
            }
            first_expiry(own_expiry, next.expires_at)
        } else {
            own_expiry
        };
        if worker.tool_result_freshness(wallet).await != Some(freshness) {
            return;
        }
        worker
            .store_tool_result(
                ToolResultCacheKey {
                    result: call.key.clone(),
                    freshness,
                },
                ToolResultCacheEntry {
                    result: result.clone(),
                    expires_at,
                },
            )
            .await;
        self.report_reusable(expires_at);
    }

    /// Tells the calling middleware layer that the result of this call can be reused until
    /// `expires_at`. Runs before the result is visible to that layer.
    pub(super) fn report_reusable(&self, expires_at: Option<Instant>) {
        if let Some(layer) = &self.calling_layer {
            layer
                .next_layer_calls
                .lock()
                .unwrap()
                .add_reusable(expires_at);
        }
    }
}

fn first_expiry(left: Option<Instant>, right: Option<Instant>) -> Option<Instant> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.min(right)),
        (expiry, None) | (None, expiry) => expiry,
    }
}

/// The definition of the tool itself, inside every layer of middleware.
fn wrapped_tool<'a>(call: &AuthorizedToolCall<'a>) -> &'a Tool {
    let last_middleware = (call.plan.len() as u32).checked_sub(2);
    match last_middleware.map(|position| call.plan.layer(position)) {
        Some(Ok(EntityInvocationPlanLayer::Middleware {
            next_effective_definition,
            ..
        })) => next_effective_definition,
        _ => call.definition,
    }
}

fn declares_ttl(tool: &Tool) -> bool {
    tool.commands
        .nodes
        .iter()
        .filter_map(|node| node.body.as_ref()?.annotations.as_ref())
        .any(|annotations| annotations.cache_ttl_nanos.is_some())
}

fn has_scope_card<Ctx: WorkerCtx>(ctx: &DurableWorkerCtx<Ctx>) -> bool {
    let scope = ctx.authority_scope_inputs();
    scope.scope.is_some() || !scope.roots.is_empty() || scope.unchecked_root_ids.is_some()
}

/// The agent whose files a tool of this owner uses. A standalone tool has no agent.
fn files_of<Ctx: WorkerCtx>(ctx: &DurableWorkerCtx<Ctx>) -> Option<AgentId> {
    let worker = ctx.public_state.worker();
    (worker.get_initial_worker_metadata().owner_kind != OwnerKind::StandaloneTool)
        .then_some(ctx.owned_agent_id().agent_id)
}

fn reusable_call(
    environment_id: EnvironmentId,
    files_of: Option<AgentId>,
    call: AuthorizedToolCall<'_>,
    authority: RequestAuthority,
) -> Option<ReusableCall> {
    let descriptor = call.descriptor;
    if descriptor.has_stdin || descriptor.has_stdout || descriptor.has_stderr {
        return None;
    }
    let annotations = call.command_annotations()?;
    let is_middleware = matches!(
        call.plan.layer(call.position).ok()?,
        EntityInvocationPlanLayer::Middleware { .. }
    );
    if !annotations.read_only || (!is_middleware && annotations.cache_ttl_nanos.is_none()) {
        return None;
    }
    let result = descriptor.output_contract.result.as_ref();
    if !is_plain_data(call.input.graph()) || !result.is_none_or(is_plain_data) {
        return None;
    }
    Some(ReusableCall {
        key: ResultCacheKey::tool(
            environment_id,
            files_of,
            call.tool_name.clone(),
            layers_digest(call.plan, call.position)?,
            &descriptor.command_path,
            call.input,
            call.env_overlay,
            authority,
            call.caller,
        ),
        ttl: annotations.cache_ttl_nanos.map(Duration::from_nanos),
        is_middleware,
    })
}

/// Whether every value of the type is data that can be copied: no stream, secret, quota token or
/// card.
fn is_plain_data(graph: &SchemaGraph) -> bool {
    !contains_stream_in_graph(graph, &graph.root)
        && matches!(find_host_managed_type(graph, &graph.root), Ok(None))
}

/// A digest of the layers of `plan` from `position` to the tool, or `None` when one of them is
/// middleware that must run on every call.
fn layers_digest(plan: &EntityInvocationPlan, position: u32) -> Option<[u8; 32]> {
    let mut hasher = blake3::Hasher::new();
    for position in position..plan.len() as u32 {
        match plan.layer(position).ok()? {
            EntityInvocationPlanLayer::Middleware {
                activation,
                parameters,
                skip_on_cache_hit,
                ..
            } => {
                if !skip_on_cache_hit {
                    return None;
                }
                // The fingerprint does not cover the parameters of the installation.
                let parameters = desert_rust::serialize_to_byte_vec(parameters).ok()?;
                hasher.update(activation.fingerprint().as_bytes());
                hasher.update(blake3::hash(&parameters).as_bytes());
            }
            EntityInvocationPlanLayer::Tool { activation } => {
                hasher.update(activation.fingerprint().as_bytes());
            }
        }
    }
    Some(*hasher.finalize().as_bytes())
}

#[cfg(test)]
mod tests;
