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

//! The oplog entries as an oplog processor receives them.
//!
//! A processor receives raw entries, and the raw form carries some records as opaque bytes. In
//! the stored oplog these records keep a user's verified claims, so that code that reads the
//! claims replays the same way. For now, a processor does not get them, and it does not get the
//! delivery state that the executor keeps for each processor installation, because that state
//! holds the installation's parameters. For the same reason, the batch request in a processor's
//! own oplog loses its `config`, the parameters of that processor's installation, and the
//! processor installations that a tool's activation pins lose their parameters, in a standalone
//! tool's `create` entry, in every `external-tool` invocation, and in the root plan of every tool
//! call. Each activation of that plan gets a fingerprint over its cleaned policy.
//!
//! This is an interim rule. Today every processor passes every permission check, and installation
//! parameters can hold plain access values. Once delivery needs the installation's permission to
//! read the source agent's oplog, and access values are typed fields, a processor gets the
//! complete entries and this cleaning goes.

#[cfg(test)]
mod tests;

use crate::model::StoredAgentInvocationPayload;
use crate::model::entity::{EntityInvocationPlanReference, EntityInvocationRequest};
use crate::model::oplog::{HostRequest, OplogEntry, OplogPayload};
use crate::model::tool::ToolActivationSnapshot;
use crate::serialization::{decode, serialize};
use desert_rust::BinaryCodec;
use std::fmt::Debug;

impl OplogEntry {
    /// The entry as an oplog processor receives it: every caller without a user's verified
    /// claims, no delivery state of a processor installation, and no installation parameters of a
    /// processor. An entry without any of them keeps its bytes.
    pub fn for_oplog_processor(mut self) -> Result<Self, String> {
        hide_from_oplog_processor(&mut self)?;
        Ok(self)
    }
}

/// Removes from `entry` what an oplog processor does not receive for now. Returns whether `entry`
/// changed.
///
/// The match names every entry kind, so that a new kind needs a decision here.
fn hide_from_oplog_processor(entry: &mut OplogEntry) -> Result<bool, String> {
    match entry {
        OplogEntry::Create { parameters, .. } => {
            let creator = parameters.create_request.caller.remove_claims();
            let tool = parameters.standalone_tool.as_mut().is_some_and(|tool| {
                let caller = tool.caller.remove_claims();
                let pinned = remove_pinned_installation_parameters(&mut tool.activation);
                caller || pinned
            });
            Ok(creator || tool)
        }
        OplogEntry::Start { request, .. } => match request {
            Some(request) => update_inline(request, remove_claims_from_host_request),
            None => Ok(false),
        },
        OplogEntry::HostStreamFrame { payload, .. } => {
            update_inline(payload, remove_claims_from_host_request)
        }
        OplogEntry::AwaitedRpc { record, .. } => update_inline(record, |record| match record {
            crate::model::oplog::AwaitedRpcRecord::Reserved { binding, .. }
            | crate::model::oplog::AwaitedRpcRecord::Bound { binding, .. } => {
                remove_claims_from_invocation(&mut binding.payload)
            }
            crate::model::oplog::AwaitedRpcRecord::Disposition { .. }
            | crate::model::oplog::AwaitedRpcRecord::Observed { .. }
            | crate::model::oplog::AwaitedRpcRecord::Acknowledged { .. }
            | crate::model::oplog::AwaitedRpcRecord::Forked { .. }
            | crate::model::oplog::AwaitedRpcRecord::CarriedReservation { .. } => Ok(false),
        }),
        OplogEntry::AgentInvocationStarted { payload, .. }
        | OplogEntry::PendingAgentInvocation { payload, .. } => {
            update_inline(payload, remove_claims_from_invocation)
        }
        OplogEntry::PendingUpdate { requester, .. }
        | OplogEntry::SimulatedCrash { requester, .. }
        | OplogEntry::ResumeRequested { requester, .. }
        | OplogEntry::Revert { requester, .. }
        | OplogEntry::ActivatePlugin { requester, .. }
        | OplogEntry::DeactivatePlugin { requester, .. } => Ok(requester.remove_claims()),
        OplogEntry::Resumed { requester, .. }
        | OplogEntry::CancelPendingInvocation { requester, .. } => Ok(requester
            .as_mut()
            .is_some_and(|requester| requester.remove_claims())),
        OplogEntry::OplogProcessorCheckpoint { delivery, .. } => Ok(delivery.take().is_some()),
        OplogEntry::SecretStandInCreated { mapping, .. } => {
            mapping.redact_stand_in();
            Ok(true)
        }
        OplogEntry::End { .. }
        | OplogEntry::Cancelled { .. }
        | OplogEntry::AgentInvocationReturned { .. }
        | OplogEntry::AgentInvocationFinished { .. }
        | OplogEntry::AgentInvocationFailed { .. }
        | OplogEntry::AgentInvocationSettled { .. }
        | OplogEntry::Suspend { .. }
        | OplogEntry::Error { .. }
        | OplogEntry::RecoverySucceeded { .. }
        | OplogEntry::Interrupted { .. }
        | OplogEntry::Exited { .. }
        | OplogEntry::SuccessfulUpdate { .. }
        | OplogEntry::FailedUpdate { .. }
        | OplogEntry::GrowMemory { .. }
        | OplogEntry::MemorySizeReconciled { .. }
        | OplogEntry::CreateResource { .. }
        | OplogEntry::DropResource { .. }
        | OplogEntry::Log { .. }
        | OplogEntry::Restart { .. }
        | OplogEntry::BeginRemoteTransaction { .. }
        | OplogEntry::PreCommitRemoteTransaction { .. }
        | OplogEntry::PreRollbackRemoteTransaction { .. }
        | OplogEntry::CommittedRemoteTransaction { .. }
        | OplogEntry::RolledBackRemoteTransaction { .. }
        | OplogEntry::Snapshot { .. }
        | OplogEntry::SetRetryPolicy { .. }
        | OplogEntry::RemoveRetryPolicy { .. }
        | OplogEntry::CardEventQueued { .. }
        | OplogEntry::CardInstalled { .. }
        | OplogEntry::CardInstallFailed { .. }
        | OplogEntry::CardRevoked { .. }
        | OplogEntry::CardExpired { .. }
        | OplogEntry::CardDerived { .. }
        | OplogEntry::CardTransferStarted { .. }
        | OplogEntry::CardTransferred { .. }
        | OplogEntry::CardRevokedCascade { .. }
        | OplogEntry::CardTransferConfirmed { .. }
        | OplogEntry::ToolAttachmentRead { .. }
        | OplogEntry::ToolAttachmentControl { .. }
        | OplogEntry::StreamRegistered { .. }
        | OplogEntry::StreamItems { .. }
        | OplogEntry::StreamTerminal { .. }
        | OplogEntry::StreamSession { .. }
        | OplogEntry::CompletionDiscarded { .. }
        | OplogEntry::CompletionDelivered { .. }
        | OplogEntry::InvocationCancelRequested { .. }
        | OplogEntry::InvocationCancelDelivered { .. }
        | OplogEntry::FilesystemOrderingPoint { .. }
        | OplogEntry::SnapshotConfirmed { .. }
        | OplogEntry::PeriodicSnapshotRejections { .. }
        | OplogEntry::SpanClosed { .. }
        | OplogEntry::RpcWaiterRegistered { .. }
        | OplogEntry::RpcWaitersWoken { .. }
        | OplogEntry::WebhookCreated { .. }
        | OplogEntry::PromiseCreated { .. }
        | OplogEntry::ToolResultContract { .. }
        | OplogEntry::WebhookClosed { .. }
        | OplogEntry::PromiseCompleted { .. }
        | OplogEntry::WebhookGate { .. }
        | OplogEntry::UpdateDrainStarted { .. } => Ok(false),
    }
}

/// Applies `update` to the value of an inline payload, and encodes the value again only when it
/// changed. An external payload is only a reference: a processor cannot read its bytes, and
/// `enrich-oplog-entries` never shows claims. Its in-memory copy goes.
fn update_inline<T>(
    payload: &mut OplogPayload<T>,
    update: impl FnOnce(&mut T) -> Result<bool, String>,
) -> Result<bool, String>
where
    T: BinaryCodec + Debug + Clone + PartialEq,
{
    match payload {
        OplogPayload::Inline(value) => update(value),
        OplogPayload::SerializedInline { bytes, cached } => {
            let mut value: T = decode(bytes).map_err(|error| error.to_string())?;
            let changed = update(&mut value)?;
            if changed {
                *bytes = serialize(&value)?;
                *cached = None;
            }
            Ok(changed)
        }
        OplogPayload::External { cached, .. } => {
            *cached = None;
            Ok(false)
        }
    }
}

/// Removes the parameters of each processor installation that a tool's activation pins:
/// those of the tool and those of each middleware occurrence. An occurrence holds its
/// installations twice, in its own provision and in its middleware's registration. The tool's own
/// configuration, environment and files stay. Returns whether the activation changed.
fn remove_pinned_installation_parameters(activation: &mut ToolActivationSnapshot) -> bool {
    let middleware = activation
        .middleware_chain
        .iter_mut()
        .flat_map(|chain| chain.occurrences.iter_mut())
        .flat_map(|occurrence| {
            [
                &mut occurrence.provision.plugins,
                &mut occurrence.middleware.provision.plugins,
            ]
        });
    let mut changed = false;
    for plugins in std::iter::once(&mut activation.registered_tool.configuration.provision.plugins)
        .chain(middleware)
    {
        for plugin in plugins
            .iter_mut()
            .filter(|plugin| !plugin.parameters.is_empty())
        {
            plugin.parameters.clear();
            changed = true;
        }
    }
    changed
}

/// Removes a user's verified claims from every caller of a stored invocation request, the
/// parameters of the processor installations that an external tool invocation's activation pins,
/// and the installation parameters from the batch request of a processor. Returns whether the
/// request changed.
fn remove_claims_from_invocation(
    payload: &mut StoredAgentInvocationPayload,
) -> Result<bool, String> {
    match payload {
        StoredAgentInvocationPayload::ManualUpdate { requester, .. } => {
            Ok(requester.remove_claims())
        }
        StoredAgentInvocationPayload::AgentInitialization { caller, .. }
        | StoredAgentInvocationPayload::AgentMethod { caller, .. }
        | StoredAgentInvocationPayload::LoadSnapshot { caller, .. }
        | StoredAgentInvocationPayload::SaveSnapshot { caller }
        | StoredAgentInvocationPayload::WebhookDelivery { caller, .. } => {
            Ok(caller.remove_claims())
        }
        // An external tool invocation stores the tool's activation, as a standalone tool's `create`
        // entry does.
        StoredAgentInvocationPayload::ExternalTool {
            caller, activation, ..
        } => {
            let caller = caller.remove_claims();
            let pinned = remove_pinned_installation_parameters(activation);
            Ok(caller || pinned)
        }
        // The batch of an oplog processor whose own oplog is processed. Its `config` holds the
        // parameters of that processor's installation.
        StoredAgentInvocationPayload::ProcessOplogEntries {
            config,
            caller,
            entries,
            ..
        } => {
            let mut changed = caller.remove_claims();
            if !config.is_empty() {
                config.clear();
                changed = true;
            }
            for entry in entries {
                changed |= hide_from_oplog_processor(entry)?;
            }
            Ok(changed)
        }
    }
}

/// Removes a user's verified claims from the caller that a tool-call request records, and the
/// parameters of the processor installations that the activations of its root plan pin. No other
/// host request records a caller or a plan.
fn remove_claims_from_host_request(request: &mut HostRequest) -> Result<bool, String> {
    let HostRequest::EntityInvocation(request) = request else {
        return Ok(false);
    };
    // The entity code encodes this record without the version byte of `serialize`.
    let mut metadata: EntityInvocationRequest = desert_rust::deserialize(&request.metadata)
        .map_err(|error| format!("failed to decode entity invocation metadata: {error}"))?;
    let caller = metadata.caller.remove_claims();
    // Only the root `Start` of a tool call holds the plan. A descendant refers to that entry.
    let plan = match &mut metadata.plan {
        EntityInvocationPlanReference::Root { plan } => {
            match plan.without_installation_parameters()? {
                Some(cleaned) => {
                    *plan = cleaned;
                    true
                }
                None => false,
            }
        }
        EntityInvocationPlanReference::Descendant { .. } => false,
    };
    if !(caller || plan) {
        return Ok(false);
    }
    request.metadata = desert_rust::serialize_to_byte_vec(&metadata)
        .map_err(|error| format!("failed to encode entity invocation metadata: {error}"))?;
    Ok(true)
}
