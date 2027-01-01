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

use golem_common::base_model::oplog::PublicSnapshotData;
use golem_common::model::oplog::{
    PluginInstallationDescription, PublicAgentInvocation, PublicOplogEntry, PublicUpdateDescription,
};
use golem_common::schema::TypedSchemaValue;
use golem_common::schema::render::value_to_cli_text;
use std::fmt::Write;

// backported from golem-cli to help debugging worker executor issues
pub fn debug_render_oplog_entry(entry: &PublicOplogEntry) -> String {
    let mut result = String::new();
    let pad = "          ";

    match entry {
        PublicOplogEntry::Create(params) => {
            let _ = writeln!(result, "CREATE");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(
                result,
                "{pad}component revision: {}",
                params.component_revision,
            );
            let _ = writeln!(result, "{pad}env:");
            for (k, v) in &params.env {
                let _ = writeln!(result, "{pad}  - {}: {}", k, v);
            }
            if let Some(parent) = params.parent.as_ref() {
                let _ = writeln!(result, "{pad}parent:            {parent}");
            }
            let _ = writeln!(result, "{pad}initial active plugins:");
            for plugin in &params.initial_active_plugins {
                let _ = writeln!(
                    result,
                    "{pad}  - plugin priority: {}",
                    plugin.plugin_priority
                );
                let inner_pad = format!("{pad}    ");
                log_plugin_description(&mut result, &inner_pad, plugin);
            }
        }
        PublicOplogEntry::Start(params) => {
            let _ = writeln!(result, "START {}", params.function_name,);
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            if let Some(parent) = params.parent_start_index {
                let _ = writeln!(result, "{pad}parent start index: {parent}");
            }
            if let Some(request) = &params.request {
                let _ = writeln!(
                    result,
                    "{pad}input:             {}",
                    typed_schema_value_to_string(request)
                );
            }
            if let Some(span) = &params.span_started {
                let _ = writeln!(result, "{pad}span started:      {span:?}");
            }
            if let Some(denial) = &params.denial {
                let _ = writeln!(result, "{pad}denied:            {denial}");
            }
        }
        PublicOplogEntry::End(params) => {
            let _ = writeln!(result, "END");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}start index:       {}", params.start_index);
            if let Some(response) = &params.response {
                let _ = writeln!(
                    result,
                    "{pad}result:            {}",
                    typed_schema_value_to_string(response)
                );
            }
            if params.forced_commit {
                let _ = writeln!(result, "{pad}forced commit:     true");
            }
            if let Some(span) = &params.span_finished {
                let _ = writeln!(result, "{pad}span finished:     {span:?}");
            }
            if let Some(attributes) = &params.span_attributes {
                let _ = writeln!(result, "{pad}span attributes:   {attributes:?}");
            }
        }
        PublicOplogEntry::Cancelled(params) => {
            let _ = writeln!(result, "CANCELLED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}start index:       {}", params.start_index);
            if let Some(partial) = &params.partial {
                let _ = writeln!(
                    result,
                    "{pad}partial result:    {}",
                    typed_schema_value_to_string(partial)
                );
            }
            if let Some(span) = &params.span_finished {
                let _ = writeln!(result, "{pad}span finished:     {span:?}");
            }
        }
        PublicOplogEntry::CompletionDiscarded(params) => {
            let _ = writeln!(result, "COMPLETION DISCARDED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}start index:       {}", params.start_index);
        }
        PublicOplogEntry::CompletionDelivered(params) => {
            let _ = writeln!(result, "COMPLETION DELIVERED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}start index:       {}", params.start_index);
        }
        PublicOplogEntry::FilesystemOrderingPoint(params) => {
            let _ = writeln!(result, "FILESYSTEM ORDERING POINT");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}anchor:            {}", params.anchor);
            let _ = writeln!(result, "{pad}point:             {}", params.point);
        }
        PublicOplogEntry::AgentInvocationStarted(params) => {
            let _ = writeln!(result, "AGENT INVOCATION STARTED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            match &params.invocation {
                PublicAgentInvocation::AgentInitialization(inner) => {
                    let _ = writeln!(result, "{pad}type:              initialization");
                    let _ = writeln!(result, "{pad}invocation id:     {}", inner.invocation_id,);
                }
                PublicAgentInvocation::AgentMethodInvocation(inner) => {
                    let _ = writeln!(result, "{pad}type:              method invocation");
                    let _ = writeln!(result, "{pad}method:            {}", inner.method_name);
                    let _ = writeln!(result, "{pad}invocation id:     {}", inner.invocation_id,);
                }
                PublicAgentInvocation::ExternalTool(inner) => {
                    let _ = writeln!(result, "{pad}type:              external tool");
                    let _ = writeln!(result, "{pad}tool:              {}", inner.tool_name);
                    let _ = writeln!(
                        result,
                        "{pad}path:              {}",
                        inner.command_path.join("/")
                    );
                    let _ = writeln!(result, "{pad}invocation id:     {}", inner.invocation_id);
                }
                PublicAgentInvocation::SaveSnapshot(_) => {
                    let _ = writeln!(result, "{pad}type:              save snapshot");
                }
                PublicAgentInvocation::LoadSnapshot(_) => {
                    let _ = writeln!(result, "{pad}type:              load snapshot");
                }
                PublicAgentInvocation::ProcessOplogEntries(_) => {
                    let _ = writeln!(result, "{pad}type:              process oplog entries");
                }
                PublicAgentInvocation::ManualUpdate(inner) => {
                    let _ = writeln!(result, "{pad}type:              manual update");
                    let _ = writeln!(result, "{pad}target revision:   {}", inner.target_revision,);
                    write_requester(&mut result, pad, &inner.requester);
                }
                PublicAgentInvocation::WebhookDelivery(inner) => {
                    let _ = writeln!(result, "{pad}type:              webhook delivery");
                    let _ = writeln!(result, "{pad}webhook:           {}", inner.webhook_number);
                    let _ = writeln!(result, "{pad}invocation id:     {}", inner.invocation_id);
                }
            }
            if let Some(caller) = params.invocation.caller() {
                let _ = writeln!(result, "{pad}original caller:   {}", caller.original);
                let _ = writeln!(result, "{pad}immediate caller:  {}", caller.immediate);
            }
            let wallet_id_hash = params
                .wallet_pin
                .wallet_token
                .wallet_id_hash
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            let _ = writeln!(result, "{pad}wallet id hash:    {wallet_id_hash}");
            let _ = writeln!(
                result,
                "{pad}wallet generation: {}",
                params.wallet_pin.wallet_token.generation
            );
            if let Some(scope_card_id) = params.wallet_pin.scope_card_id {
                let _ = writeln!(result, "{pad}scope card:        {scope_card_id}");
            }
            for ancestors in &params.ancestors {
                let _ = writeln!(result, "{pad}ancestors:         {ancestors}");
            }
        }
        PublicOplogEntry::AgentInvocationReturned(params) => {
            let _ = writeln!(result, "AGENT INVOCATION RETURNED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}invocation id:     {}", params.invocation_id);
            let _ = writeln!(result, "{pad}result:            {:?}", params.result);
        }
        PublicOplogEntry::AgentInvocationFinished(params) => {
            let _ = writeln!(result, "AGENT INVOCATION FINISHED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}invocation id:     {}", params.invocation_id);
            let _ = writeln!(result, "{pad}consumed fuel:     {}", params.consumed_fuel,);
            let _ = writeln!(result, "{pad}result:            {:?}", params.result);
        }
        PublicOplogEntry::AgentInvocationFailed(params) => {
            let _ = writeln!(result, "AGENT INVOCATION FAILED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}invocation id:     {}", params.invocation_id);
            let _ = writeln!(result, "{pad}start index:       {}", params.start_index);
            let _ = writeln!(result, "{pad}error:             {}", params.error);
        }
        PublicOplogEntry::AgentInvocationSettled(params) => {
            let _ = writeln!(result, "AGENT INVOCATION SETTLED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}invocation id:     {}", params.invocation_id);
            let _ = writeln!(result, "{pad}consumed fuel:     {}", params.consumed_fuel);
        }
        PublicOplogEntry::Suspend(params) => {
            let _ = writeln!(result, "SUSPEND");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
        }
        PublicOplogEntry::Error(params) => {
            let _ = writeln!(result, "ERROR");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}kind:              {:?}", params.kind);
            if let Some(invocation_id) = &params.invocation_id {
                let _ = writeln!(result, "{pad}invocation id:     {invocation_id}");
            }
            let _ = writeln!(result, "{pad}error:             {}", params.error);
            let _ = writeln!(result, "{pad}retry from:        {}", params.retry_from);
            if let Some(retry_at) = &params.retry_at {
                let _ = writeln!(result, "{pad}retry at:          {retry_at}");
            }
            if let Some(retrying_start_index) = &params.retrying_start_index {
                let _ = writeln!(result, "{pad}retrying start:    {retrying_start_index}");
            }
        }
        PublicOplogEntry::RecoverySucceeded(params) => {
            let _ = writeln!(result, "RECOVERY SUCCEEDED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
        }
        PublicOplogEntry::Interrupted(params) => {
            let _ = writeln!(result, "INTERRUPTED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
        }
        PublicOplogEntry::Exited(params) => {
            let _ = writeln!(result, "EXITED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
        }
        PublicOplogEntry::PendingAgentInvocation(params) => {
            match &params.invocation {
                PublicAgentInvocation::AgentInitialization(inner_params) => {
                    let _ = writeln!(result, "ENQUEUED AGENT INITIALIZATION");
                    let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
                    let _ = writeln!(
                        result,
                        "{pad}invocation id:     {}",
                        inner_params.invocation_id,
                    );
                }
                PublicAgentInvocation::AgentMethodInvocation(inner_params) => {
                    let _ = writeln!(result, "ENQUEUED INVOCATION {}", inner_params.method_name,);
                    let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
                    let _ = writeln!(
                        result,
                        "{pad}invocation id:     {}",
                        inner_params.invocation_id,
                    );
                }
                PublicAgentInvocation::ExternalTool(inner_params) => {
                    let _ = writeln!(result, "ENQUEUED EXTERNAL TOOL {}", inner_params.tool_name);
                    let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
                    let _ = writeln!(
                        result,
                        "{pad}path:              {}",
                        inner_params.command_path.join("/")
                    );
                    let _ = writeln!(
                        result,
                        "{pad}invocation id:     {}",
                        inner_params.invocation_id
                    );
                }
                PublicAgentInvocation::SaveSnapshot(_) => {
                    let _ = writeln!(result, "ENQUEUED SAVE SNAPSHOT");
                    let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
                }
                PublicAgentInvocation::LoadSnapshot(_) => {
                    let _ = writeln!(result, "ENQUEUED LOAD SNAPSHOT");
                    let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
                }
                PublicAgentInvocation::ProcessOplogEntries(_) => {
                    let _ = writeln!(result, "ENQUEUED PROCESS OPLOG ENTRIES");
                    let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
                }
                PublicAgentInvocation::ManualUpdate(inner_params) => {
                    let _ = writeln!(result, "ENQUEUED MANUAL UPDATE");
                    let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
                    let _ = writeln!(
                        result,
                        "{pad}target revision: {}",
                        inner_params.target_revision,
                    );
                    write_requester(&mut result, pad, &inner_params.requester);
                }
                PublicAgentInvocation::WebhookDelivery(inner_params) => {
                    let _ = writeln!(result, "ENQUEUED WEBHOOK DELIVERY");
                    let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
                    let _ = writeln!(
                        result,
                        "{pad}webhook:           {}",
                        inner_params.webhook_number
                    );
                    let _ = writeln!(
                        result,
                        "{pad}request bytes:     {}",
                        inner_params.request.size_bytes()
                    );
                }
            }
            if let Some(caller) = params.invocation.caller() {
                let _ = writeln!(result, "{pad}original caller:   {}", caller.original);
                let _ = writeln!(result, "{pad}immediate caller:  {}", caller.immediate);
            }
            for ancestors in &params.ancestors {
                let _ = writeln!(result, "{pad}ancestors:         {ancestors}");
            }
        }
        PublicOplogEntry::PendingUpdate(params) => {
            let _ = writeln!(result, "ENQUEUED UPDATE");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}target revision:   {}", params.target_revision,);
            match &params.description {
                PublicUpdateDescription::Automatic(_) => {
                    let _ = writeln!(result, "{pad}type:              automatic");
                }
                PublicUpdateDescription::SnapshotAssistedAutomatic(_) => {
                    let _ = writeln!(
                        result,
                        "{pad}type:              snapshot-assisted automatic"
                    );
                }
                PublicUpdateDescription::SnapshotBased(inner_params) => {
                    let _ = writeln!(result, "{pad}type:              snapshot based");
                    if let Some(name) = &inner_params.filesystem_snapshot {
                        let _ = writeln!(result, "{pad}filesystem:        {name}");
                    }
                }
            }
            write_requester(&mut result, pad, &params.requester);
        }
        PublicOplogEntry::SuccessfulUpdate(params) => {
            let _ = writeln!(result, "SUCCESSFUL UPDATE");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}target revision:   {}", params.target_revision,);
            let _ = writeln!(result, "{pad}new active plugins:");
            for plugin in &params.new_active_plugins {
                let _ = writeln!(
                    result,
                    "{pad}  - plugin priority: {}",
                    plugin.plugin_priority,
                );
                let inner_pad = format!("{pad}    ");
                log_plugin_description(&mut result, &inner_pad, plugin);
            }
        }
        PublicOplogEntry::FailedUpdate(params) => {
            let _ = writeln!(result, "FAILED UPDATE");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}target revision:   {}", params.target_revision,);
            let _ = writeln!(result, "{pad}failure class:     {}", params.failure_class);
            if let Some(details) = &params.details {
                let _ = writeln!(result, "{pad}error:             {details}");
            }
            if let Some(divergence) = &params.divergence {
                let _ = writeln!(result, "{pad}divergence:        {divergence}");
            }
        }
        PublicOplogEntry::GrowMemory(params) => {
            let _ = writeln!(result, "GROW MEMORY");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}increase:          {}", params.delta,);
        }
        PublicOplogEntry::MemorySizeReconciled(params) => {
            let _ = writeln!(result, "MEMORY SIZE RECONCILED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}allocated bytes:   {}", params.bytes);
        }
        PublicOplogEntry::CreateResource(params) => {
            let _ = writeln!(result, "CREATE RESOURCE");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}resource id:       {}", params.id);
        }
        PublicOplogEntry::DropResource(params) => {
            let _ = writeln!(result, "DROP RESOURCE");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}resource id:       {}", params.id);
        }
        PublicOplogEntry::Log(params) => {
            let _ = writeln!(result, "LOG");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}level:             {:?}", params.level,);
            let _ = writeln!(result, "{pad}message:           {}", params.message);
        }
        PublicOplogEntry::Restart(params) => {
            let _ = writeln!(result, "RESTART");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
        }
        PublicOplogEntry::Resumed(params) => {
            let _ = writeln!(result, "RESUMED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            if let Some(requester) = &params.requester {
                write_requester(&mut result, pad, requester);
            }
        }
        PublicOplogEntry::ActivatePlugin(params) => {
            let _ = writeln!(result, "ACTIVATE PLUGIN");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(
                result,
                "{pad}plugin priority:   {}",
                params.plugin.plugin_priority,
            );
            log_plugin_description(&mut result, pad, &params.plugin);
            write_requester(&mut result, pad, &params.requester);
        }
        PublicOplogEntry::DeactivatePlugin(params) => {
            let _ = writeln!(result, "DEACTIVATE PLUGIN");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(
                result,
                "{pad}plugin priority:   {}",
                params.plugin.plugin_priority,
            );
            log_plugin_description(&mut result, pad, &params.plugin);
            write_requester(&mut result, pad, &params.requester);
        }
        PublicOplogEntry::Revert(params) => {
            let _ = writeln!(result, "REVERT");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(
                result,
                "{pad}to oplog index:    {}",
                params.dropped_region.start.previous(),
            );
            write_requester(&mut result, pad, &params.requester);
        }
        PublicOplogEntry::SimulatedCrash(params) => {
            let _ = writeln!(result, "SIMULATED CRASH");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            write_requester(&mut result, pad, &params.requester);
        }
        PublicOplogEntry::ResumeRequested(params) => {
            let _ = writeln!(result, "RESUME REQUESTED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            write_requester(&mut result, pad, &params.requester);
        }
        PublicOplogEntry::CancelPendingInvocation(params) => {
            let _ = writeln!(result, "CANCEL INVOCATION");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}invocation id:     {}", params.invocation_id,);
            if let Some(requester) = &params.requester {
                write_requester(&mut result, pad, requester);
            }
            if let Some(reason) = params.removal_reason {
                let _ = writeln!(result, "{pad}removal reason:    {reason}");
            }
        }
        PublicOplogEntry::InvocationCancelRequested(params) => {
            let _ = writeln!(result, "INVOCATION CANCEL REQUESTED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}invocation id:     {}", params.invocation_id);
        }
        PublicOplogEntry::InvocationCancelDelivered(params) => {
            let _ = writeln!(result, "INVOCATION CANCEL DELIVERED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}invocation id:     {}", params.invocation_id);
        }
        PublicOplogEntry::BeginRemoteTransaction(params) => {
            let _ = writeln!(result, "BEGIN REMOTE TRANSACTION");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}transaction id:    {}", params.transaction_id);
        }
        PublicOplogEntry::PreCommitRemoteTransaction(params) => {
            let _ = writeln!(result, "PRE COMMIT REMOTE TRANSACTION");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}begin index:       {}", params.begin_index);
        }
        PublicOplogEntry::PreRollbackRemoteTransaction(params) => {
            let _ = writeln!(result, "PRE ROLLBACK REMOTE TRANSACTION");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}begin index:       {}", params.begin_index);
        }
        PublicOplogEntry::CommittedRemoteTransaction(params) => {
            let _ = writeln!(result, "COMMITED REMOTE TRANSACTION");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}begin index:       {}", params.begin_index);
        }
        PublicOplogEntry::RolledBackRemoteTransaction(params) => {
            let _ = writeln!(result, "ROLLED BACK REMOTE TRANSACTION");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}begin index:       {}", params.begin_index);
        }
        PublicOplogEntry::Snapshot(params) => {
            let _ = writeln!(result, "SNAPSHOT");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            if let Some(name) = &params.filesystem_snapshot {
                let _ = writeln!(result, "{pad}filesystem:        {name}");
            }
            match &params.data {
                PublicSnapshotData::Raw(data) => {
                    let _ = writeln!(result, "{pad}MIME type:         {}", data.mime_type);
                    let _ = writeln!(result, "{pad}length:            {}", data.data.len());
                }
                PublicSnapshotData::Json(data) => {
                    let _ = writeln!(result, "{pad}MIME type:         application/json");
                    let _ = writeln!(result, "{pad}JSON:              {}", data.data);
                }
                PublicSnapshotData::Multipart(data) => {
                    use golem_common::base_model::oplog::MultipartPartData;

                    let _ = writeln!(result, "{pad}MIME type:         {}", data.mime_type);
                    for part in &data.parts {
                        let data_summary = match &part.data {
                            MultipartPartData::Json(json) => {
                                serde_json::to_string_pretty(&json.data)
                                    .unwrap_or_else(|_| format!("{:?}", json.data))
                            }
                            MultipartPartData::Raw(raw) => {
                                format!("({} bytes)", raw.data.len())
                            }
                        };
                        let _ = writeln!(
                            result,
                            "{pad}part:              {} [{}]: {}",
                            part.name, part.content_type, data_summary
                        );
                    }
                }
            }
        }
        PublicOplogEntry::SnapshotConfirmed(params) => {
            let _ = writeln!(result, "SNAPSHOT CONFIRMED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(
                result,
                "{pad}filesystem:        {}",
                params.filesystem_snapshot
            );
        }
        PublicOplogEntry::PeriodicSnapshotRejections(params) => {
            let _ = writeln!(result, "PERIODIC SNAPSHOT REJECTIONS");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}indexes:           {:?}", params.indexes);
        }
        PublicOplogEntry::SpanClosed(params) => {
            let _ = writeln!(result, "SPAN CLOSED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            if let Some(start_index) = &params.resource_start_index {
                let _ = writeln!(result, "{pad}resource start:    {start_index}");
            }
            let _ = writeln!(result, "{pad}span finished:     {:?}", params.span_finished);
        }
        PublicOplogEntry::SecretStandInCreated(params) => {
            let _ = writeln!(result, "SECRET STAND-IN CREATED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}secret:            {}", params.secret);
        }
        PublicOplogEntry::RpcWaiterRegistered(params) => {
            let _ = writeln!(result, "RPC WAITER REGISTERED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}invocation id:     {}", params.invocation_id);
            let _ = writeln!(result, "{pad}waiter:            {}", params.waiter_agent_id);
            let _ = writeln!(
                result,
                "{pad}waiter env:        {}",
                params.waiter_environment_id
            );
            let _ = writeln!(
                result,
                "{pad}waiter fingerprint: {}",
                params.waiter_fingerprint
            );
        }
        PublicOplogEntry::RpcWaitersWoken(params) => {
            let _ = writeln!(result, "RPC WAITERS WOKEN");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}invocation id:     {}", params.invocation_id);
        }
        PublicOplogEntry::WebhookCreated(params) => {
            let _ = writeln!(result, "WEBHOOK CREATED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}number:            {}", params.number);
            let _ = writeln!(result, "{pad}kind:              {}", params.kind);
            let _ = writeln!(
                result,
                "{pad}methods:           {}",
                params.options.methods.join(", ")
            );
        }
        PublicOplogEntry::PromiseCreated(params) => {
            let _ = writeln!(result, "PROMISE CREATED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}number:            {}", params.number);
            let _ = writeln!(
                result,
                "{pad}created by:        {}",
                params.creating_invocation_id
            );
        }
        PublicOplogEntry::ToolResultContract(params) => {
            let _ = writeln!(result, "TOOL RESULT CONTRACT");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(
                result,
                "{pad}declares result:   {}",
                params.result.is_some()
            );
        }
        PublicOplogEntry::WebhookClosed(params) => {
            let _ = writeln!(result, "WEBHOOK CLOSED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}number:            {}", params.number);
        }
        PublicOplogEntry::PromiseCompleted(params) => {
            let _ = writeln!(result, "PROMISE COMPLETED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}number:            {}", params.number);
        }
        PublicOplogEntry::UpdateDrainStarted(params) => {
            let _ = writeln!(result, "UPDATE DRAIN STARTED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(
                result,
                "{pad}update attempt:    {}",
                params.update_attempt_index
            );
            let _ = writeln!(result, "{pad}deadline:          {}", params.deadline);
        }
        PublicOplogEntry::WebhookGate(params) => {
            let _ = writeln!(result, "WEBHOOK GATE");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}number:            {}", params.number);
            let _ = writeln!(result, "{pad}open:              {}", params.open);
        }
        PublicOplogEntry::OplogProcessorCheckpoint(params) => {
            let _ = writeln!(result, "OPLOG PROCESSOR CHECKPOINT");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(
                result,
                "{pad}plugin:            {} v{}",
                params.plugin.plugin_name, params.plugin.plugin_version
            );
            let _ = writeln!(result, "{pad}target:            {}", params.target_agent_id);
            let _ = writeln!(result, "{pad}confirmed up to:   {}", params.confirmed_up_to);
            let _ = writeln!(result, "{pad}sending up to:     {}", params.sending_up_to);
        }
        PublicOplogEntry::SetRetryPolicy(params) => {
            let _ = writeln!(result, "SET RETRY POLICY");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}name:              {}", params.policy.name);
            let _ = writeln!(result, "{pad}priority:          {}", params.policy.priority);
        }
        PublicOplogEntry::RemoveRetryPolicy(params) => {
            let _ = writeln!(result, "REMOVE RETRY POLICY");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}name:              {}", params.name);
        }
        PublicOplogEntry::CardRevoked(params) => {
            let _ = writeln!(result, "CARD REVOKED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(
                result,
                "{pad}queued event:      {:?}",
                params.queued_event_index
            );
            let _ = writeln!(result, "{pad}card id:           {}", params.card_id);
            let _ = writeln!(
                result,
                "{pad}wallet generation: {}",
                params.wallet_generation
            );
        }
        PublicOplogEntry::CardExpired(params) => {
            let _ = writeln!(result, "CARD EXPIRED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}card id:           {}", params.card_id);
            let _ = writeln!(
                result,
                "{pad}wallet generation: {}",
                params.wallet_generation
            );
        }
        PublicOplogEntry::CardEventQueued(params) => {
            let _ = writeln!(result, "CARD EVENT QUEUED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}card id:           {}", params.event.card_id());
        }
        PublicOplogEntry::CardInstalled(params) => {
            let _ = writeln!(result, "CARD INSTALLED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(
                result,
                "{pad}queued event:      {:?}",
                params.queued_event_index
            );
            let _ = writeln!(result, "{pad}card id:           {}", params.card_id);
            let _ = writeln!(
                result,
                "{pad}wallet generation: {}",
                params.wallet_generation
            );
        }
        PublicOplogEntry::CardInstallFailed(params) => {
            let _ = writeln!(result, "CARD INSTALL FAILED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(
                result,
                "{pad}queued event:      {}",
                params.queued_event_index
            );
            let _ = writeln!(result, "{pad}card id:           {}", params.card_id);
            let _ = writeln!(result, "{pad}reason:            {:?}", params.reason);
        }
        PublicOplogEntry::CardDerived(params) => {
            let _ = writeln!(result, "CARD DERIVED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}card id:           {}", params.card_id);
            let _ = writeln!(result, "{pad}parent ids:        {:?}", params.parent_ids);
            let _ = writeln!(
                result,
                "{pad}wallet generation: {}",
                params.wallet_generation
            );
        }
        PublicOplogEntry::CardTransferStarted(params) => {
            let _ = writeln!(result, "CARD TRANSFER STARTED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}transfer id:       {}", params.transfer_id);
            let _ = writeln!(result, "{pad}card id:           {}", params.card_id);
            let _ = writeln!(result, "{pad}target holder:     {:?}", params.target_holder);
            let _ = writeln!(
                result,
                "{pad}source generation: {}",
                params.source_wallet_generation
            );
        }
        PublicOplogEntry::CardTransferred(params) => {
            let _ = writeln!(result, "CARD TRANSFER ADMITTED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}transfer id:       {}", params.transfer_id);
            let _ = writeln!(result, "{pad}source card id:    {}", params.source_card_id);
            let _ = writeln!(
                result,
                "{pad}installed card id: {}",
                params.installed_card_id
            );
            let _ = writeln!(result, "{pad}target holder:     {:?}", params.target_holder);
            let _ = writeln!(
                result,
                "{pad}target generation: {}",
                params.target_wallet_generation
            );
        }
        PublicOplogEntry::CardRevokedCascade(params) => {
            let _ = writeln!(result, "CARD REVOKED CASCADE");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(
                result,
                "{pad}revoked card ids:  {:?}",
                params.revoked_card_ids
            );
            let _ = writeln!(
                result,
                "{pad}local generation:  {}",
                params.local_wallet_generation
            );
        }
        PublicOplogEntry::CardTransferConfirmed(params) => {
            let _ = writeln!(result, "CARD TRANSFER CONFIRMED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}transfer id:       {}", params.transfer_id);
            let _ = writeln!(result, "{pad}source card id:    {}", params.source_card_id);
            let _ = writeln!(
                result,
                "{pad}installed card id: {}",
                params.installed_card_id
            );
            let _ = writeln!(result, "{pad}target holder:     {:?}", params.target_holder);
        }
        PublicOplogEntry::HostStreamFrame(params) => {
            let _ = writeln!(result, "HOST STREAM FRAME");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(
                result,
                "{pad}parent start index: {}",
                params.parent_start_index
            );
            let _ = writeln!(result, "{pad}kind:              {:?}", params.kind);
            let _ = writeln!(
                result,
                "{pad}payload:           {}",
                typed_schema_value_to_string(&params.payload)
            );
        }
        PublicOplogEntry::ToolAttachmentControl(params) => {
            let _ = writeln!(result, "TOOL ATTACHMENT CONTROL");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(
                result,
                "{pad}attachment:        {}",
                typed_schema_value_to_string(&params.attachment)
            );
            let _ = writeln!(
                result,
                "{pad}transition:        {}",
                typed_schema_value_to_string(&params.transition)
            );
        }
        PublicOplogEntry::ToolAttachmentRead(params) => {
            let _ = writeln!(result, "TOOL ATTACHMENT READ");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(
                result,
                "{pad}observation:       {}",
                typed_schema_value_to_string(&params.observation)
            );
            let _ = writeln!(result, "{pad}payload:           {:?}", params.payload);
        }
        PublicOplogEntry::StreamRegistered(params) => {
            let _ = writeln!(result, "STREAM REGISTERED");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(
                result,
                "{pad}record:            {}",
                typed_schema_value_to_string(&params.record)
            );
        }
        PublicOplogEntry::StreamItems(params) => {
            let _ = writeln!(result, "STREAM ITEMS");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(
                result,
                "{pad}record:            {}",
                typed_schema_value_to_string(&params.record)
            );
        }
        PublicOplogEntry::StreamTerminal(params) => {
            let _ = writeln!(result, "STREAM TERMINAL");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(
                result,
                "{pad}record:            {}",
                typed_schema_value_to_string(&params.record)
            );
        }
        PublicOplogEntry::AwaitedRpc(params) => {
            let _ = writeln!(result, "AWAITED RPC");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(result, "{pad}invocation:        {}", params.invocation_id);
            let _ = writeln!(result, "{pad}record kind:       {}", params.record_kind);
        }
        PublicOplogEntry::StreamSession(params) => {
            let _ = writeln!(result, "STREAM SESSION");
            let _ = writeln!(result, "{pad}at:                {}", params.timestamp);
            let _ = writeln!(
                result,
                "{pad}record:            {}",
                typed_schema_value_to_string(&params.record)
            );
        }
    }

    result
}

/// Who requested an update, in both roles.
fn write_requester(
    output: &mut String,
    pad: &str,
    requester: &golem_common::model::caller::PublicCaller,
) {
    let _ = writeln!(output, "{pad}original requester:  {}", requester.original);
    let _ = writeln!(output, "{pad}immediate requester: {}", requester.immediate);
}

fn log_plugin_description(output: &mut String, pad: &str, value: &PluginInstallationDescription) {
    let _ = writeln!(output, "{pad}plugin name:       {}", value.plugin_name);
    let _ = writeln!(output, "{pad}plugin version:    {}", value.plugin_version,);
    let _ = writeln!(
        output,
        "{pad}plugin parameters:    {}",
        value.plugin_version,
    );
    for (k, v) in &value.parameters {
        let _ = writeln!(output, "{pad}  - {}: {}", k, v);
    }
}

fn typed_schema_value_to_string(value: &TypedSchemaValue) -> String {
    value_to_cli_text(value.graph(), value.root_type(), value.value())
        .unwrap_or_else(|_| format!("{value:?}"))
}
