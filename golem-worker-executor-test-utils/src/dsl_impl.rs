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

use super::TestWorkerExecutor;
use crate::component_writer::CachedAnalysis;
use anyhow::anyhow;
use bytes::Bytes;
use golem_api_grpc::proto::golem::worker::{
    AgentInvocationMode, AgentKey as ProtoAgentKey, AgentTarget as ProtoAgentTarget,
    InvocationSessionResult, InvocationStart, LogEvent, UpdateMode, agent_target,
};
use golem_api_grpc::proto::golem::workerexecutor;
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    CancelInvocationRequest, CompletePromiseRequest, ConnectWorkerRequest, CreateWorkerRequest,
    CreateWorkerResponse, CreateWorkerSuccessResponse, DeleteWorkerRequest, ForkWorkerRequest,
    GetAgentLogRequest, GetAgentMetadataRequest, GetFileContentsRequest, GetFileSystemNodeRequest,
    GetOplogEntryRequest, GetWorkersMetadataRequest, GetWorkersMetadataSuccessResponse,
    InterruptWorkerRequest, ResolveRevertLastInvocationsRequest, ResumeWorkerRequest,
    RevertWorkerRequest, SearchOplogRequest, SimulateCrashRequest, UpdateWorkerRequest,
    cancel_invocation_response, complete_promise_response, create_worker_response,
    delete_worker_response, get_agent_log_response, get_oplog_entry_response, get_oplog_response,
    get_workers_metadata_response, interrupt_worker_response,
    resolve_revert_last_invocations_response, resume_worker_response, revert_worker_response,
    search_oplog_response, simulate_crash_response, update_worker_response,
};
use golem_common::base_model::component_metadata::{
    AgentTypeProvisionConfig, ConfigBinding, ConfigBindings,
};
use golem_common::base_model::worker::TypedAgentConfigEntry;
use golem_common::model::PromiseId;
use golem_common::model::account::AccountEmail;
use golem_common::model::agent::OwnedAgentId;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::agent::{
    AgentConfigEntryDto, AgentFileSystemNode, AgentMetadataDto, AgentUpdateMode, RevertWorkerTarget,
};
use golem_common::model::agent::{AgentFileContentHash, AgentTypeName};
use golem_common::model::caller::{Caller, ClaimVisibility};
use golem_common::model::component::{
    AgentFilePath, AgentTypeProvisionConfigCreation, AgentTypeProvisionConfigUpdate,
    ArchiveFilePath, ComponentDto, ComponentId, ComponentName, ComponentRevision, ConfigBindingDto,
    InitialAgentFile,
};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::filesystem::{
    FileByteSelection, FileReadError, FileReadExtent, FileReadHead, FileReadMode, FileReadSource,
};
use golem_common::model::oplog::{AgentLogLine, PublicOplogEntryWithIndex, PublicOplogPageEntry};
use golem_common::model::tool::{ToolBindingInput, ToolName};
use golem_common::model::{AgentFilter, IdempotencyKey, InvocationRequestKey, ScanCursor};
use golem_common::model::{AgentId, OplogIndex};
use golem_common::schema::AgentTypeSchema;
use golem_common::schema::validation::validate_value;
use golem_common::schema::{SchemaGraph, SchemaValue, TypedSchemaValue};
use golem_common::widen_infallible;
use golem_schema::schema::render::from_json_value;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::{ComponentFileSystemNode, UpdateDrainOptions};
use golem_service_base::replayable_stream::ReplayableStream;
use golem_test_framework::components::redis::Redis;
use golem_test_framework::dsl::invocation_session::{
    SessionTerminal, invocation_target, proto_agent_key,
};
use golem_test_framework::dsl::{AgentResult, TestDsl, WorkerLogEventStream};
use golem_test_framework::model::IFSEntry;
use golem_worker_executor::services::agent_types::local_type_id;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use tonic::Streaming;
use uuid::Uuid;

fn result_agent_id(
    environment_id: EnvironmentId,
    agent_id: Option<golem_api_grpc::proto::golem::worker::AgentId>,
) -> anyhow::Result<OwnedAgentId> {
    let agent_id: AgentId = agent_id
        .ok_or_else(|| anyhow!("The response has no agent ID"))?
        .try_into()
        .map_err(|err| anyhow!("Invalid agent ID in the response: {err}"))?;
    Ok(OwnedAgentId::new(environment_id, &agent_id))
}

/// The failure of an oplog read, with its typed worker error for `downcast_ref`.
fn oplog_read_failure(
    context: &str,
    error: golem_api_grpc::proto::golem::worker::v1::WorkerExecutionError,
) -> anyhow::Error {
    let message = format!("{context}: {error:?}");
    match WorkerExecutorError::try_from(error) {
        Ok(error) => anyhow::Error::new(error).context(message),
        Err(_) => anyhow!(message),
    }
}

impl TestWorkerExecutor {
    /// Interrupts the agent through the executor's internal interrupt, as the worker service
    /// does to clean up an unfinished HTTP session.
    #[tracing::instrument(level = "info", skip_all, fields(%agent_id))]
    pub async fn interrupt(&self, agent_id: &OwnedAgentId) -> anyhow::Result<()> {
        let response = self
            .client
            .clone()
            .interrupt_worker(InterruptWorkerRequest {
                agent_id: Some(agent_id.agent_id.into()),
                environment_id: Some(agent_id.environment_id.into()),
                auth_ctx: Some(self.auth_ctx().into()),
                expected_fingerprint: None,
            })
            .await?
            .into_inner();

        match response.result {
            Some(interrupt_worker_response::Result::Success(_)) => Ok(()),
            Some(interrupt_worker_response::Result::Failure(error)) => {
                panic!("Failed to interrupt worker: {error:?}")
            }
            _ => panic!("Failed to interrupt worker: unknown error"),
        }
    }

    /// Converts the entries of an oplog page, and reads each entry that the page omitted in
    /// full. Tests then see the full oplog, like `golem agent oplog` without `--omit-payloads`.
    async fn full_oplog_entries(
        &self,
        agent_id: &AgentId,
        environment_id: EnvironmentId,
        page_entries: Vec<golem_api_grpc::proto::golem::worker::OplogPageEntry>,
        claims: ClaimVisibility,
    ) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        let mut result = Vec::with_capacity(page_entries.len());
        for page_entry in page_entries {
            let page_entry = PublicOplogPageEntry::try_from(page_entry)
                .map_err(|err| anyhow!("Failed to convert oplog entry: {err}"))?;
            match page_entry {
                PublicOplogPageEntry::Included(entry) => result.push(entry),
                PublicOplogPageEntry::Omitted(omitted) => result.push(
                    self.read_oplog_entry(
                        agent_id,
                        environment_id,
                        omitted.oplog_index,
                        Some(omitted.component_revision),
                        claims,
                    )
                    .await?,
                ),
            }
        }
        Ok(result)
    }

    /// The executor's `GetInvocation` answer for the invocation of an agent.
    pub async fn get_invocation(
        &self,
        agent_id: &AgentId,
        environment_id: EnvironmentId,
        invocation_id: golem_common::model::InvocationId,
    ) -> anyhow::Result<
        Result<
            Option<golem_api_grpc::proto::golem::workerexecutor::v1::InvocationSummary>,
            golem_api_grpc::proto::golem::worker::v1::WorkerExecutionError,
        >,
    > {
        Ok(self
            .get_invocation_with_caller(
                agent_id,
                environment_id,
                invocation_id,
                false,
                golem_common::model::caller::ClaimVisibility::Hidden,
                None,
            )
            .await?
            .map(|success| success.invocation))
    }

    /// The executor's whole `GetInvocation` answer. With `include_caller`, it reads the caller
    /// from the request entry with `claims`; a shown-claims read names the authorized request
    /// entry in `expected_request_index`.
    pub async fn get_invocation_with_caller(
        &self,
        agent_id: &AgentId,
        environment_id: EnvironmentId,
        invocation_id: golem_common::model::InvocationId,
        include_caller: bool,
        claims: golem_common::model::caller::ClaimVisibility,
        expected_request_index: Option<u64>,
    ) -> anyhow::Result<
        Result<
            golem_api_grpc::proto::golem::workerexecutor::v1::GetInvocationSuccess,
            golem_api_grpc::proto::golem::worker::v1::WorkerExecutionError,
        >,
    > {
        use golem_api_grpc::proto::golem::workerexecutor::v1::{
            GetInvocationRequest, get_invocation_response,
        };
        let response = self
            .client
            .clone()
            .get_invocation(GetInvocationRequest {
                agent_id: Some((*agent_id).into()),
                environment_id: Some(environment_id.into()),
                auth_ctx: Some(self.auth_ctx().into()),
                invocation_id: Some(invocation_id.into()),
                claims: claims.to_protobuf(),
                expected_request_index,
                include_caller,
            })
            .await?
            .into_inner();
        match response.result {
            Some(get_invocation_response::Result::Success(success)) => Ok(Ok(success)),
            Some(get_invocation_response::Result::Failure(error)) => Ok(Err(error)),
            None => Err(anyhow!("Empty get invocation response")),
        }
    }

    /// The executor's `ListInvocations` answer. `request` names the filters, page size and
    /// cursor; the agent, environment and caller are filled in.
    pub async fn list_invocations(
        &self,
        agent_id: &AgentId,
        environment_id: EnvironmentId,
        request: golem_api_grpc::proto::golem::workerexecutor::v1::ListInvocationsRequest,
    ) -> anyhow::Result<
        Result<
            golem_api_grpc::proto::golem::workerexecutor::v1::ListInvocationsSuccess,
            golem_api_grpc::proto::golem::worker::v1::WorkerExecutionError,
        >,
    > {
        use golem_api_grpc::proto::golem::workerexecutor::v1::{
            ListInvocationsRequest, list_invocations_response,
        };
        let response = self
            .client
            .clone()
            .list_invocations(ListInvocationsRequest {
                agent_id: Some((*agent_id).into()),
                environment_id: Some(environment_id.into()),
                auth_ctx: Some(self.auth_ctx().into()),
                ..request
            })
            .await?
            .into_inner();
        match response.result {
            Some(list_invocations_response::Result::Success(success)) => Ok(Ok(success)),
            Some(list_invocations_response::Result::Failure(error)) => Ok(Err(error)),
            None => Err(anyhow!("Empty list invocations response")),
        }
    }

    /// The executor's `LookupInvocations` answer for the caller's idempotency key.
    pub async fn lookup_invocations(
        &self,
        agent_id: &AgentId,
        environment_id: EnvironmentId,
        idempotency_key: &IdempotencyKey,
        operation: Option<&str>,
    ) -> anyhow::Result<
        Result<
            Vec<golem_api_grpc::proto::golem::workerexecutor::v1::InvocationSummary>,
            golem_api_grpc::proto::golem::worker::v1::WorkerExecutionError,
        >,
    > {
        use golem_api_grpc::proto::golem::workerexecutor::v1::{
            LookupInvocationsRequest, lookup_invocations_response,
        };
        let response = self
            .client
            .clone()
            .lookup_invocations(LookupInvocationsRequest {
                agent_id: Some((*agent_id).into()),
                environment_id: Some(environment_id.into()),
                auth_ctx: Some(self.auth_ctx().into()),
                idempotency_key: Some(idempotency_key.clone().into()),
                operation: operation.map(str::to_string),
                scope: self.idempotency_scope().map(Into::into),
            })
            .await?
            .into_inner();
        match response.result {
            Some(lookup_invocations_response::Result::Success(success)) => {
                Ok(Ok(success.invocations))
            }
            Some(lookup_invocations_response::Result::Failure(error)) => Ok(Err(error)),
            None => Err(anyhow!("Empty lookup invocations response")),
        }
    }

    /// Reads one oplog entry in full through the streaming `GetOplogEntry` call.
    pub async fn get_oplog_entry(
        &self,
        agent_id: &AgentId,
        environment_id: EnvironmentId,
        oplog_index: OplogIndex,
        component_revision: Option<ComponentRevision>,
    ) -> anyhow::Result<PublicOplogEntryWithIndex> {
        self.read_oplog_entry(
            agent_id,
            environment_id,
            oplog_index,
            component_revision,
            ClaimVisibility::Hidden,
        )
        .await
    }

    /// Reads one oplog entry in full. A read whose scan for the component revision spends the
    /// executor's allowance gives no entry; the next read continues the scan where it stopped.
    async fn read_oplog_entry(
        &self,
        agent_id: &AgentId,
        environment_id: EnvironmentId,
        oplog_index: OplogIndex,
        component_revision: Option<ComponentRevision>,
        claims: ClaimVisibility,
    ) -> anyhow::Result<PublicOplogEntryWithIndex> {
        let mut revision_scan = None;
        loop {
            let mut stream = self
                .client
                .clone()
                .get_oplog_entry(GetOplogEntryRequest {
                    agent_id: Some((*agent_id).into()),
                    environment_id: Some(environment_id.into()),
                    auth_ctx: Some(self.auth_ctx().into()),
                    oplog_index: oplog_index.into(),
                    component_revision: component_revision.map(Into::into),
                    claims: claims.to_protobuf(),
                    expected_fingerprint: None,
                    revision_scan: revision_scan.take(),
                    scan_allowance: None,
                })
                .await?
                .into_inner();

            let mut scan = None;
            let mut encoded = Vec::new();
            while let Some(response) = stream.message().await? {
                match response.result {
                    Some(get_oplog_entry_response::Result::Scan(frame)) => scan = Some(frame),
                    Some(get_oplog_entry_response::Result::Chunk(chunk)) => encoded.extend(chunk),
                    Some(get_oplog_entry_response::Result::Failure(error)) => {
                        return Err(oplog_read_failure(
                            &format!("Failed to get oplog entry {oplog_index}"),
                            error,
                        ));
                    }
                    None => return Err(anyhow!("Empty oplog entry response")),
                }
            }
            if encoded.is_empty() {
                revision_scan = Some(
                    scan.and_then(|scan| scan.revision_scan)
                        .ok_or_else(|| anyhow!("Oplog entry response without entry or scan"))?,
                );
                continue;
            }
            let entry: golem_api_grpc::proto::golem::worker::OplogEntryWithIndex =
                prost::Message::decode(encoded.as_slice())?;
            return PublicOplogEntryWithIndex::try_from(entry)
                .map_err(|err| anyhow!("Failed to convert oplog entry {oplog_index}: {err}"));
        }
    }

    /// Opens a session for `start` and reads it to the end, as a non-streaming caller does: it
    /// fails on a stream frame, and returns the result or the typed
    /// [`InvocationError`](crate::InvocationError).
    pub async fn invoke_agent_session(
        &self,
        start: InvocationStart,
    ) -> anyhow::Result<InvocationSessionResult> {
        let outcome = self.open_session(start).await?.collect().await?;
        match outcome.terminal {
            SessionTerminal::Succeeded => outcome
                .result
                .ok_or_else(|| anyhow!("invocation completed without a result")),
            SessionTerminal::Failed(error) | SessionTerminal::Rejected(error) => Err(error.into()),
        }
    }

    /// Invokes `method_name` on the existing agent `agent_id` of `component` and awaits its
    /// result. An ID target never creates an agent: an unknown ID fails the invocation.
    #[tracing::instrument(level = "info", skip_all, fields(component_id = %component.id, %agent_id, method_name))]
    pub async fn invoke_and_await_agent_by_id(
        &self,
        component: &ComponentDto,
        agent_id: &OwnedAgentId,
        idempotency_key: Option<&IdempotencyKey>,
        method_name: &str,
        params: TypedSchemaValue,
    ) -> anyhow::Result<AgentResult> {
        let request_key = InvocationRequestKey::external(self.idempotency_scope(), idempotency_key);
        self.invoke_and_await_target(
            component,
            ProtoAgentTarget {
                target: Some(agent_target::Target::Id(agent_id.agent_id.into())),
            },
            None,
            request_key,
            idempotency_key,
            None,
            None,
            method_name,
            params,
        )
        .await
    }

    /// Invokes `method_name` on the agent `agent_id` of `component` as `caller`, and lends the
    /// call `scope_card`, as a calling agent lends a scope card to the method that it invokes.
    #[tracing::instrument(level = "info", skip_all, fields(component_id = %component.id, %agent_id, method_name))]
    pub async fn invoke_and_await_agent_with_scope_card(
        &self,
        component: &ComponentDto,
        agent_id: &ParsedAgentKey,
        caller: Caller,
        scope_card: &golem_common::model::card::ScopeCard,
        method_name: &str,
        params: TypedSchemaValue,
    ) -> anyhow::Result<AgentResult> {
        let request_key = InvocationRequestKey::external(self.idempotency_scope(), None);
        let (target, constructor) = invocation_target(
            component,
            agent_id,
            &request_key.owner_key(method_name),
            || {
                Ok(local_type_id(
                    component.environment_id,
                    &agent_id.agent_type,
                ))
            },
        )?;
        self.invoke_and_await_target(
            component,
            target,
            constructor,
            request_key,
            None,
            Some(caller),
            Some(scope_card),
            method_name,
            params,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    #[tracing::instrument(level = "debug", skip_all)]
    async fn invoke_and_await_target(
        &self,
        component: &ComponentDto,
        target: ProtoAgentTarget,
        constructor: Option<ProtoAgentKey>,
        request_key: InvocationRequestKey,
        idempotency_key: Option<&IdempotencyKey>,
        principal: Option<Caller>,
        scope_card: Option<&golem_common::model::card::ScopeCard>,
        method_name: &str,
        params: TypedSchemaValue,
    ) -> anyhow::Result<AgentResult> {
        let mut start = self
            .invocation(component, method_name)
            .with_component_id()
            .input(params)?
            .caller(principal.unwrap_or_else(Caller::anonymous))
            .build()?;
        start.scope_card = scope_card
            .map(golem_api_grpc::proto::golem::worker::EncodedScopeCard::try_from)
            .transpose()
            .map_err(|error| anyhow!("invalid scope card: {error}"))?;
        start.target = Some(target);
        start.constructor = constructor;
        start.idempotency_key = idempotency_key.cloned().map(Into::into);
        start.request_key = Some(request_key.into());
        let result = self.invoke_agent_session(start).await?;

        let worker_agent_id = result_agent_id(component.environment_id, result.agent_id)?;
        let value = match result.result {
            Some(
                golem_api_grpc::proto::golem::worker::invocation_session_result::Result::MethodResult(proto_value),
            ) => Some(
                SchemaValue::try_from(proto_value)
                    .map_err(|err| anyhow!("SchemaValue conversion error: {err}"))?,
            ),
            Some(golem_api_grpc::proto::golem::worker::invocation_session_result::Result::NoResult(_))
            | None => None,
            Some(golem_api_grpc::proto::golem::worker::invocation_session_result::Result::ToolResult(_)) => {
                return Err(anyhow!("agent invocation returned an external-tool result"));
            }
        };
        let background_failure = result
            .background_failure
            .map(|failure| {
                WorkerExecutorError::try_from(failure)
                    .map(|error| error.to_string())
                    .map_err(|error| anyhow!("invalid background failure: {error}"))
            })
            .transpose()?;
        Ok(AgentResult::new(value, worker_agent_id).with_background_failure(background_failure))
    }
}

#[async_trait::async_trait]
impl TestDsl for TestWorkerExecutor {
    type WorkerError = WorkerExecutorError;

    fn redis(&self) -> Arc<dyn Redis> {
        self.deps.redis.clone()
    }

    fn account_email(&self) -> AccountEmail {
        AccountEmail::new("test@golem")
    }

    #[tracing::instrument(level = "info", skip_all, fields(wasm_name, name))]
    async fn store_component_with(
        &self,
        wasm_name: &str,
        environment_id: EnvironmentId,
        name: &str,
        unique: bool,
        agent_type_provision_configs: BTreeMap<AgentTypeName, AgentTypeProvisionConfigCreation>,
        tool_agent_bindings: BTreeMap<ToolName, BTreeMap<AgentTypeName, ToolBindingInput>>,
        files_for_archive: Vec<IFSEntry>,
    ) -> anyhow::Result<ComponentDto> {
        if agent_type_provision_configs
            .values()
            .any(|c| !c.plugin_installations.is_empty())
        {
            return Err(anyhow!("Plugins aren't supported in worker executor tests"));
        }
        if !tool_agent_bindings.is_empty() {
            return Err(anyhow!(
                "Tool agent bindings must be installed through the worker executor test deployment state"
            ));
        }

        let component_directory = &self.deps.component_directory;

        let source_path = component_directory.join(format!("{wasm_name}.wasm"));

        let original_source_hash = blake3::hash(&std::fs::read(&source_path)?);

        let component_name = if unique {
            let uuid = Uuid::new_v4();
            ComponentName(format!("{name}-{uuid}"))
        } else {
            ComponentName(name.to_string())
        };

        let mut file_map: HashMap<ArchiveFilePath, (AgentFileContentHash, u64)> = HashMap::new();
        for ifs_entry in &files_for_archive {
            let full_source_path = component_directory.join(&ifs_entry.source_path);
            let data = tokio::fs::read(&full_source_path).await?;
            let size = data.len() as u64;
            let content_hash = self
                .deps
                .initial_agent_files_service
                .put_if_not_exists(
                    environment_id,
                    data.map_error(widen_infallible::<anyhow::Error>)
                        .map_item(|i| i.map_err(widen_infallible::<anyhow::Error>)),
                )
                .await?;
            file_map.insert(
                ArchiveFilePath(ifs_entry.target_path.clone()),
                (content_hash, size),
            );
        }

        let analyzed_component = self
            .deps
            .component_writer
            .analyze_component_metadata(&source_path, Some(original_source_hash))
            .await?;

        let stored_provision_configs: BTreeMap<AgentTypeName, AgentTypeProvisionConfig> =
            agent_type_provision_configs
                .into_iter()
                .map(|(agent_type_name, creation)| -> anyhow::Result<_> {
                    let files: Vec<InitialAgentFile> = creation
                        .files
                        .iter()
                        .filter_map(|(archive_path, options)| {
                            file_map
                                .get(archive_path)
                                .map(|(hash, size)| InitialAgentFile {
                                    content_hash: *hash,
                                    path: options.target_path.clone(),
                                    permissions: options.permissions,
                                    size: *size,
                                })
                        })
                        .collect();
                    let config = parse_provision_config_from_cached_analysis(
                        &analyzed_component,
                        &agent_type_name,
                        creation.config,
                    )?;
                    Ok((
                        agent_type_name,
                        AgentTypeProvisionConfig {
                            initial_permissions: creation.initial_permissions.to_polymorphic_card(),
                            env: creation.env,
                            files,
                            config,
                            plugins: vec![],
                        },
                    ))
                })
                .collect::<anyhow::Result<_>>()?;

        let component = {
            if unique {
                self.deps
                    .component_writer
                    .add_component(
                        &source_path,
                        &component_name.0,
                        stored_provision_configs,
                        environment_id,
                        self.context.application_id,
                        self.context.account_id,
                        Some(original_source_hash),
                    )
                    .await
                    .expect("Failed to add component")
            } else {
                self.deps
                    .component_writer
                    .get_or_add_component(
                        &source_path,
                        &component_name.0,
                        stored_provision_configs,
                        environment_id,
                        self.context.application_id,
                        self.context.account_id,
                        Some(original_source_hash),
                    )
                    .await
            }
        };

        Ok(component.into())
    }

    #[tracing::instrument(level = "info", skip_all, fields(%component_id))]
    async fn get_latest_component_revision(
        &self,
        component_id: &ComponentId,
    ) -> anyhow::Result<ComponentDto> {
        let component = self
            .deps
            .component_writer
            .get_latest_component_metadata(component_id)
            .await?;
        Ok(component.into())
    }

    #[tracing::instrument(level = "info", skip_all, fields(%component_id, revision))]
    async fn get_component_at_revision(
        &self,
        component_id: &ComponentId,
        revision: ComponentRevision,
    ) -> anyhow::Result<ComponentDto> {
        let component = self
            .deps
            .component_writer
            .get_component_metadata_at_revision(component_id, revision)
            .await?;
        Ok(component.into())
    }

    #[tracing::instrument(level = "info", skip_all, fields(%component_id, previous_revision))]
    async fn update_component_with(
        &self,
        component_id: &ComponentId,
        previous_revision: ComponentRevision,
        wasm_name: Option<&str>,
        agent_type_provision_config_updates: Option<
            BTreeMap<AgentTypeName, AgentTypeProvisionConfigUpdate>,
        >,
        files_for_archive: Vec<IFSEntry>,
    ) -> anyhow::Result<ComponentDto> {
        if let Some(ref updates) = agent_type_provision_config_updates
            && updates.values().any(|u| !u.plugin_updates.is_empty())
        {
            return Err(anyhow!(
                "Plugin updates aren't supported in worker executor tests"
            ));
        }

        let latest_revision = self
            .deps
            .component_writer
            .get_latest_component_metadata(component_id)
            .await?;

        if latest_revision.revision != previous_revision {
            return Err(anyhow!(
                "Unexpected previous revision. wanted {previous_revision} but found {}",
                latest_revision.revision
            ));
        };

        let component_dir = &self.deps.component_directory;

        let (source_path, original_source_hash) = if let Some(wasm_name) = wasm_name {
            let source_path = component_dir.join(format!("{wasm_name}.wasm"));
            let original_hash = blake3::hash(&std::fs::read(&source_path)?);
            (Some(source_path), Some(original_hash))
        } else {
            (None, None)
        };

        // Upload new files
        let mut file_map: std::collections::HashMap<ArchiveFilePath, (AgentFileContentHash, u64)> =
            std::collections::HashMap::new();
        for ifs_entry in &files_for_archive {
            let full_source_path = component_dir.join(&ifs_entry.source_path);
            let data = tokio::fs::read(&full_source_path).await?;
            let size = data.len() as u64;
            let content_hash = self
                .deps
                .initial_agent_files_service
                .put_if_not_exists(
                    latest_revision.environment_id,
                    data.map_error(widen_infallible::<anyhow::Error>)
                        .map_item(|i| i.map_err(widen_infallible::<anyhow::Error>)),
                )
                .await?;
            file_map.insert(
                ArchiveFilePath(ifs_entry.target_path.clone()),
                (content_hash, size),
            );
        }

        // Merge updates into existing provision configs
        let new_provision_configs = if let Some(updates) = agent_type_provision_config_updates {
            let mut configs = latest_revision
                .metadata
                .agent_type_provision_configs()
                .clone();
            for (agent_type_name, update) in updates {
                let existing = configs.get(&agent_type_name).cloned().ok_or_else(|| {
                    anyhow::anyhow!("Missing provision config for agent type {agent_type_name}")
                })?;

                let new_env = update.env.unwrap_or(existing.env);
                let new_config = match update.config {
                    Some(config) => parse_provision_config_from_component_metadata(
                        &latest_revision.metadata,
                        &agent_type_name,
                        config,
                    )?,
                    None => existing.config,
                };

                let mut files: std::collections::HashMap<AgentFilePath, InitialAgentFile> =
                    existing
                        .files
                        .into_iter()
                        .map(|f| (f.path.clone(), f))
                        .collect();
                for path in &update.files_to_remove {
                    files.remove(path);
                }
                for (archive_path, options) in &update.files_to_add_or_update {
                    if let Some((hash, size)) = file_map.get(archive_path) {
                        files.insert(
                            options.target_path.clone(),
                            InitialAgentFile {
                                path: options.target_path.clone(),
                                content_hash: *hash,
                                permissions: options.permissions,
                                size: *size,
                            },
                        );
                    }
                }

                configs.insert(
                    agent_type_name,
                    AgentTypeProvisionConfig {
                        initial_permissions: update
                            .initial_permissions
                            .map(|initial_permission| initial_permission.to_polymorphic_card())
                            .unwrap_or(existing.initial_permissions),
                        env: new_env,
                        files: files.into_values().collect(),
                        config: new_config,
                        plugins: existing.plugins,
                    },
                );
            }
            Some(configs)
        } else {
            None
        };

        let component = self
            .deps
            .component_writer
            .update_component(
                component_id,
                source_path.as_deref(),
                new_provision_configs,
                original_source_hash,
            )
            .await?;

        Ok(component.into())
    }

    #[tracing::instrument(level = "info", skip_all, fields(%component_id, %key))]
    async fn try_start_agent_with(
        &self,
        component_id: &ComponentId,
        key: ParsedAgentKey,
        env: HashMap<String, String>,
        config: Vec<AgentConfigEntryDto>,
    ) -> anyhow::Result<Result<OwnedAgentId, WorkerExecutorError>> {
        let latest_revision = self.get_latest_component_revision(component_id).await?;
        let upsert = env.is_empty() && config.is_empty();

        let response = self
            .client
            .clone()
            .create_worker(CreateWorkerRequest {
                ancestors: Default::default(),
                constructor: Some(proto_agent_key(&key)?),
                unkeyed_id: None,
                component_id: Some((*component_id).into()),
                component_owner_account_id: Some(latest_revision.account_id.into()),
                environment_id: Some(latest_revision.environment_id.into()),
                env,
                config: config.into_iter().map(|lac| lac.into()).collect(),
                ignore_already_existing: upsert,
                auth_ctx: Some(self.auth_ctx().into()),
                caller: Some(Caller::anonymous().into()),
                invocation_context: None,
                idempotency_key: None,
                freshness_disposition: 0,
                invocation: None,
            })
            .await?;

        let response = response.into_inner();

        match response.result {
            None => panic!("No response from create_worker"),
            Some(create_worker_response::Result::Success(success)) => Ok(Ok(result_agent_id(
                latest_revision.environment_id,
                success.agent_id,
            )?)),
            Some(create_worker_response::Result::Failure(error)) => Ok(Err(error
                .try_into()
                .map_err(|e| anyhow!("Failed converting error: {e}"))?)),
        }
    }

    #[tracing::instrument(level = "info", skip_all, fields(component_id = %component.id, %agent_id, method_name))]
    async fn invoke_agent_with_key(
        &self,
        component: &ComponentDto,
        agent_id: &ParsedAgentKey,
        idempotency_key: &IdempotencyKey,
        method_name: &str,
        params: TypedSchemaValue,
    ) -> anyhow::Result<()> {
        let start = self
            .invocation(component, method_name)
            .on_key(agent_id)
            .with_component_id()
            .input(params)?
            .idempotency_key(idempotency_key)
            .with_request_key()
            .mode(AgentInvocationMode::Schedule)
            .build()?;
        self.invoke_agent_session(start).await?;
        Ok(())
    }

    #[tracing::instrument(level = "info", skip_all, fields(component_id = %component.id, %agent_id, method_name))]
    async fn invoke_and_await_agent_impl(
        &self,
        component: &ComponentDto,
        agent_id: &ParsedAgentKey,
        idempotency_key: Option<&IdempotencyKey>,
        principal: Option<Caller>,
        method_name: &str,
        params: TypedSchemaValue,
    ) -> anyhow::Result<AgentResult> {
        let request_key = InvocationRequestKey::external(self.idempotency_scope(), idempotency_key);
        let (target, constructor) = invocation_target(
            component,
            agent_id,
            &request_key.owner_key(method_name),
            || {
                Ok(local_type_id(
                    component.environment_id,
                    &agent_id.agent_type,
                ))
            },
        )?;
        self.invoke_and_await_target(
            component,
            target,
            constructor,
            request_key,
            idempotency_key,
            principal,
            None,
            method_name,
            params,
        )
        .await
    }

    #[tracing::instrument(level = "info", skip_all, fields(%agent_id))]
    async fn revert(
        &self,
        agent_id: &OwnedAgentId,
        target: RevertWorkerTarget,
    ) -> anyhow::Result<()> {
        let resolved_revert = match &target {
            RevertWorkerTarget::RevertToOplogIndex(_) => None,
            RevertWorkerTarget::RevertLastInvocations(target) => {
                let response = self
                    .client
                    .clone()
                    .resolve_revert_last_invocations(ResolveRevertLastInvocationsRequest {
                        agent_id: Some(agent_id.agent_id.into()),
                        number_of_invocations: target.number_of_invocations,
                        environment_id: Some(agent_id.environment_id.into()),
                        auth_ctx: Some(self.auth_ctx().into()),
                    })
                    .await?
                    .into_inner();
                match response.result {
                    Some(resolve_revert_last_invocations_response::Result::Success(resolved)) => {
                        Some(resolved)
                    }
                    Some(resolve_revert_last_invocations_response::Result::Failure(error)) => {
                        return Err(anyhow!("Failed to resolve revert: {error:?}"));
                    }
                    None => return Err(anyhow!("Failed to resolve revert: unknown error")),
                }
            }
        };

        let response = self
            .client
            .clone()
            .revert_worker(RevertWorkerRequest {
                agent_id: Some(agent_id.agent_id.into()),
                environment_id: Some(agent_id.environment_id.into()),
                target: Some(target.into()),
                auth_ctx: Some(self.auth_ctx().into()),
                caller: Some(self.requester().into()),
                expected_fingerprint: None,
                resolved_revert,
            })
            .await?
            .into_inner();

        match response.result {
            Some(revert_worker_response::Result::Success(_)) => Ok(()),
            Some(revert_worker_response::Result::Failure(error)) => {
                let message = format!("Failed to revert worker: {error:?}");
                Err(anyhow::Error::new(
                    WorkerExecutorError::try_from(error).map_err(anyhow::Error::msg)?,
                )
                .context(message))
            }
            _ => Err(anyhow!("Failed to revert worker: unknown error")),
        }
    }

    #[tracing::instrument(level = "info", skip_all, fields(%agent_id))]
    async fn get_oplog(
        &self,
        agent_id: &OwnedAgentId,
        from: OplogIndex,
    ) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        self.read_full_oplog(agent_id, from, ClaimVisibility::Hidden)
            .await
    }

    #[tracing::instrument(level = "info", skip_all, fields(%agent_id))]
    async fn get_oplog_with_claims(
        &self,
        agent_id: &OwnedAgentId,
        from: OplogIndex,
    ) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        self.read_full_oplog(agent_id, from, ClaimVisibility::Shown)
            .await
    }

    #[tracing::instrument(level = "info", skip_all, fields(%agent_id, query))]
    async fn get_oplog_last_index(&self, agent_id: &OwnedAgentId) -> anyhow::Result<u64> {
        let response = self
            .client
            .clone()
            .get_oplog(workerexecutor::v1::GetOplogRequest {
                agent_id: Some(agent_id.agent_id.into()),
                environment_id: Some(agent_id.environment_id.into()),
                from_oplog_index: None,
                cursor: None,
                count: 1,
                auth_ctx: Some(self.auth_ctx().into()),
                to_oplog_index: None,
                scan_allowance: None,
                claims: ClaimVisibility::Hidden.to_protobuf(),
                expected_fingerprint: None,
            })
            .await?
            .into_inner();

        match response.result {
            Some(get_oplog_response::Result::Success(chunk)) => Ok(chunk.last_index),
            Some(get_oplog_response::Result::Failure(error)) => {
                Err(anyhow!("Failed to get oplog last index: {error:?}"))
            }
            None => Err(anyhow!("Failed to get oplog last index: empty response")),
        }
    }

    async fn search_oplog(
        &self,
        agent_id: &OwnedAgentId,
        query: &str,
    ) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        let mut result = Vec::new();
        let mut cursor = None;

        loop {
            let chunk = self
                .client
                .clone()
                .search_oplog(SearchOplogRequest {
                    agent_id: Some(agent_id.agent_id.into()),
                    environment_id: Some(agent_id.environment_id.into()),
                    cursor,
                    count: 100,
                    query: query.to_string(),
                    auth_ctx: Some(self.auth_ctx().into()),
                    claims: ClaimVisibility::Hidden.to_protobuf(),
                    expected_fingerprint: None,
                })
                .await?
                .into_inner();

            if let Some(chunk) = chunk.result {
                match chunk {
                    search_oplog_response::Result::Success(chunk) => {
                        result.extend(
                            self.full_oplog_entries(
                                &agent_id.agent_id,
                                agent_id.environment_id,
                                chunk.entries,
                                ClaimVisibility::Hidden,
                            )
                            .await?,
                        );
                        match chunk.next {
                            Some(next) => cursor = Some(next),
                            None => break,
                        }
                    }
                    search_oplog_response::Result::Failure(error) => {
                        return Err(oplog_read_failure("Failed to search oplog", error));
                    }
                }
            } else {
                break;
            }
        }

        Ok(result)
    }

    async fn get_agent_log(&self, agent_id: &OwnedAgentId) -> anyhow::Result<Vec<AgentLogLine>> {
        let mut result = Vec::new();
        let mut cursor = None;

        loop {
            let response = self
                .client
                .clone()
                .get_agent_log(GetAgentLogRequest {
                    agent_id: Some(agent_id.agent_id.into()),
                    environment_id: Some(agent_id.environment_id.into()),
                    auth_ctx: Some(self.auth_ctx().into()),
                    cursor,
                    count: 100,
                    expected_fingerprint: None,
                })
                .await?
                .into_inner();

            match response.result {
                Some(get_agent_log_response::Result::Success(page)) => {
                    // The executor's recorded-output page holds only `Log` entries.
                    for entry in self
                        .full_oplog_entries(
                            &agent_id.agent_id,
                            agent_id.environment_id,
                            page.entries,
                            ClaimVisibility::Hidden,
                        )
                        .await?
                    {
                        let index = entry.oplog_index;
                        result.push(AgentLogLine::from_oplog_entry(entry).ok_or_else(|| {
                            anyhow!("the recorded output holds a non-log entry at {index}")
                        })?);
                    }
                    match page.next {
                        Some(next) => cursor = Some(next),
                        None => break,
                    }
                }
                Some(get_agent_log_response::Result::Failure(error)) => {
                    return Err(anyhow::Error::new(
                        WorkerExecutorError::try_from(error).map_err(anyhow::Error::msg)?,
                    )
                    .context("Failed to read the agent log"));
                }
                None => return Err(anyhow!("Failed to read the agent log: empty response")),
            }
        }

        Ok(result)
    }

    #[tracing::instrument(level = "info", skip_all, fields(%agent_id))]
    async fn simulated_crash(&self, agent_id: &OwnedAgentId) -> anyhow::Result<()> {
        let response = self
            .client
            .clone()
            .simulate_crash(SimulateCrashRequest {
                agent_id: Some(agent_id.agent_id.into()),
                environment_id: Some(agent_id.environment_id.into()),
                auth_ctx: Some(self.auth_ctx().into()),
                caller: Some(self.requester().into()),
                expected_fingerprint: None,
            })
            .await?
            .into_inner();

        match response.result {
            Some(simulate_crash_response::Result::Success(_)) => Ok(()),
            Some(simulate_crash_response::Result::Failure(error)) => {
                panic!("Failed to simulate a crash: {error:?}")
            }
            _ => panic!("Failed to simulate a crash: unknown error"),
        }
    }

    #[tracing::instrument(level = "info", skip_all, fields(%agent_id, force))]
    async fn resume(&self, agent_id: &OwnedAgentId, force: bool) -> anyhow::Result<()> {
        let response = self
            .client
            .clone()
            .resume_worker(ResumeWorkerRequest {
                agent_id: Some(agent_id.agent_id.into()),
                environment_id: Some(agent_id.environment_id.into()),
                force: Some(force),
                auth_ctx: Some(self.auth_ctx().into()),
                caller: Some(self.requester().into()),
                expected_fingerprint: None,
                wake: false,
            })
            .await?
            .into_inner();

        match response.result {
            Some(resume_worker_response::Result::Success(_)) => Ok(()),
            Some(resume_worker_response::Result::Failure(error)) => {
                Err(anyhow!("Failed to resume worker: {error:?}"))
            }
            None => Err(anyhow!("No response from resume worker")),
        }
    }

    #[tracing::instrument(level = "info", skip_all, fields(%environment_id, %promise_id))]
    async fn complete_promise(
        &self,
        environment_id: &EnvironmentId,
        promise_id: &PromiseId,
        data: Vec<u8>,
    ) -> anyhow::Result<()> {
        let response = self
            .client
            .clone()
            .complete_promise(CompletePromiseRequest {
                promise_id: Some(promise_id.clone().into()),
                environment_id: Some((*environment_id).into()),
                data,
                auth_ctx: Some(self.auth_ctx().into()),
            })
            .await?
            .into_inner();

        match response.result {
            Some(complete_promise_response::Result::Success(_)) => Ok(()),
            Some(complete_promise_response::Result::Failure(error)) => {
                Err(anyhow!("Failed to resume worker: {error:?}"))
            }
            None => Err(anyhow!("No response from resume worker")),
        }
    }

    #[tracing::instrument(level = "info", skip_all, fields(%agent_id))]
    async fn make_worker_log_event_stream(
        &self,
        agent_id: &OwnedAgentId,
    ) -> anyhow::Result<impl WorkerLogEventStream> {
        let stream = self
            .client
            .clone()
            .connect_worker(ConnectWorkerRequest {
                agent_id: Some(agent_id.agent_id.into()),
                environment_id: Some(agent_id.environment_id.into()),
                component_owner_account_id: Some(self.context.account_id.into()),
                auth_ctx: Some(self.auth_ctx().into()),
                caller: Some(Caller::anonymous().into()),
            })
            .await?
            .into_inner();

        Ok(GrpcWorkerLogEventStream(stream))
    }

    #[tracing::instrument(level = "info", skip_all, fields(%agent_id, target_revision, disable_wakeup))]
    async fn auto_update_worker(
        &self,
        agent_id: &OwnedAgentId,
        target_revision: ComponentRevision,
        disable_wakeup: bool,
    ) -> anyhow::Result<()> {
        self.update_worker_as_caller(
            agent_id,
            AgentUpdateMode::Automatic,
            target_revision,
            disable_wakeup,
            self.requester(),
        )
        .await
        .map(|_| ())
    }

    #[tracing::instrument(level = "info", skip_all, fields(%agent_id, target_revision, disable_wakeup))]
    async fn snapshot_assisted_update_worker(
        &self,
        agent_id: &OwnedAgentId,
        target_revision: ComponentRevision,
        disable_wakeup: bool,
    ) -> anyhow::Result<()> {
        self.update_worker_as_caller(
            agent_id,
            AgentUpdateMode::Automatic,
            target_revision,
            disable_wakeup,
            self.requester(),
        )
        .await
        .map(|_| ())
    }

    #[tracing::instrument(level = "info", skip_all, fields(%agent_id, target_revision, disable_wakeup))]
    async fn manual_update_worker(
        &self,
        agent_id: &OwnedAgentId,
        target_revision: ComponentRevision,
        disable_wakeup: bool,
    ) -> anyhow::Result<()> {
        self.manual_update_worker_with_drain(
            agent_id,
            target_revision,
            disable_wakeup,
            UpdateDrainOptions::default(),
        )
        .await
        .map(|_| ())
    }

    #[tracing::instrument(level = "info", skip_all, fields(%agent_id, target_revision, disable_wakeup, ?drain))]
    async fn manual_update_worker_with_drain(
        &self,
        agent_id: &OwnedAgentId,
        target_revision: ComponentRevision,
        disable_wakeup: bool,
        drain: UpdateDrainOptions,
    ) -> anyhow::Result<OplogIndex> {
        self.request_update(
            agent_id,
            AgentUpdateMode::Manual,
            target_revision,
            disable_wakeup,
            drain,
            self.requester(),
        )
        .await
    }

    #[tracing::instrument(level = "info", skip_all, fields(%agent_id, ?mode, target_revision, disable_wakeup))]
    async fn update_worker_as_caller(
        &self,
        agent_id: &OwnedAgentId,
        mode: AgentUpdateMode,
        target_revision: ComponentRevision,
        disable_wakeup: bool,
        caller: Caller,
    ) -> anyhow::Result<OplogIndex> {
        self.request_update(
            agent_id,
            mode,
            target_revision,
            disable_wakeup,
            UpdateDrainOptions::default(),
            caller,
        )
        .await
    }

    #[tracing::instrument(level = "info", skip_all, fields(%agent_id))]
    async fn delete_worker(&self, agent_id: &OwnedAgentId) -> anyhow::Result<()> {
        let fingerprint = self.get_worker_metadata(agent_id).await?.fingerprint;
        self.delete_worker_with_fingerprint(agent_id, fingerprint)
            .await
    }

    #[tracing::instrument(level = "info", skip_all, fields(%agent_id))]
    async fn get_worker_metadata_opt(
        &self,
        agent_id: &OwnedAgentId,
    ) -> anyhow::Result<Option<AgentMetadataDto>> {
        let response = self
            .client
            .clone()
            .get_agent_metadata(GetAgentMetadataRequest {
                agent_id: Some(agent_id.agent_id.into()),
                environment_id: Some(agent_id.environment_id.into()),
                auth_ctx: Some(self.auth_ctx().into()),
                include_retained_start: false,
                accepted_tool_input: None,
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(anyhow!(
                "No response from golem-worker-executor invoke call"
            )),
            Some(workerexecutor::v1::get_agent_metadata_response::Result::Success(result)) => {
                Ok(Some(result
                    .try_into()
                    .map_err(|e| anyhow!("Failed converting worker metadata: {e}"))?))
            }
            Some(workerexecutor::v1::get_agent_metadata_response::Result::Failure(error)) => {
                match error {
                    golem_api_grpc::proto::golem::worker::v1::WorkerExecutionError {
                        error: Some(golem_api_grpc::proto::golem::worker::v1::worker_execution_error::Error::AgentNotFound(_)),
                    } => Ok(None),
                    _ => Err(match WorkerExecutorError::try_from(error.clone()) {
                        Ok(error) => anyhow!("Failed getting worker metadata: {error}"),
                        Err(_) => anyhow!("Failed getting worker metadata: {error:?}"),
                    }),
                }
            }
        }
    }

    #[tracing::instrument(level = "info", skip_all, fields(%environment_id, %agent_type))]
    async fn get_workers_metadata(
        &self,
        environment_id: &EnvironmentId,
        agent_type: &AgentTypeName,
        filter: Option<AgentFilter>,
        cursor: ScanCursor,
        count: u64,
        precise: bool,
    ) -> anyhow::Result<(Option<ScanCursor>, Vec<AgentMetadataDto>)> {
        let response = self
            .client
            .clone()
            .get_workers_metadata(GetWorkersMetadataRequest {
                type_id: local_type_id(*environment_id, agent_type).get(),
                environment_id: Some((*environment_id).into()),
                filter: filter.map(|f| f.into()),
                cursor: Some(cursor.into()),
                count,
                precise,
                page_scan: None,
                auth_ctx: Some(self.auth_ctx().into()),
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(anyhow!("No response from get_workers_metadata")),
            Some(get_workers_metadata_response::Result::Success(
                GetWorkersMetadataSuccessResponse {
                    workers, cursor, ..
                },
            )) => Ok((
                cursor.map(|c| c.into()),
                workers
                    .into_iter()
                    .map(|w| w.try_into())
                    .collect::<Result<_, _>>()
                    .map_err(|e| anyhow!("Failed converting worker metadata: {e}"))?,
            )),
            Some(get_workers_metadata_response::Result::Failure(error)) => {
                Err(anyhow!("Failed to get workers metadata: {error:?}"))
            }
        }
    }

    #[tracing::instrument(level = "info", skip_all, fields(%agent_id))]
    async fn cancel_invocation(
        &self,
        agent_id: &OwnedAgentId,
        idempotency_key: &golem_common::model::InvocationId,
    ) -> anyhow::Result<bool> {
        let response = self
            .client
            .clone()
            .cancel_invocation(CancelInvocationRequest {
                agent_id: Some(agent_id.agent_id.into()),
                idempotency_key: Some((*idempotency_key).into()),
                environment_id: Some(agent_id.environment_id.into()),
                auth_ctx: Some(self.auth_ctx().into()),
                caller: Some(self.requester().into()),
                expected_fingerprint: None,
            })
            .await?
            .into_inner();

        match response.result {
            Some(cancel_invocation_response::Result::Success(canceled)) => Ok(canceled),
            Some(cancel_invocation_response::Result::Failure(error)) => {
                Err(anyhow!("Failed to cancel invocation: {error:?}"))
            }
            _ => Err(anyhow!("Failed to cancel invocation: unknown error")),
        }
    }

    #[tracing::instrument(level = "info", skip_all, fields(%agent_id, path))]
    async fn list_files(
        &self,
        agent_id: &OwnedAgentId,
        path: &str,
        latest: bool,
    ) -> anyhow::Result<(FileReadSource, Vec<AgentFileSystemNode>)> {
        let mode = if latest {
            FileReadMode::Latest
        } else {
            FileReadMode::NewestSnapshot
        };
        self.list_files_in_mode(agent_id, path, mode).await
    }

    async fn read_file(
        &self,
        agent_id: &OwnedAgentId,
        path: &str,
        latest: bool,
    ) -> anyhow::Result<(FileReadSource, Bytes)> {
        let mode = if latest {
            FileReadMode::Latest
        } else {
            FileReadMode::NewestSnapshot
        };
        self.read_file_in_mode(agent_id, path, mode).await
    }

    #[tracing::instrument(level = "info", skip_all, fields(%source_agent_id))]
    async fn fork_worker(
        &self,
        source_agent_id: &OwnedAgentId,
        oplog_index: OplogIndex,
    ) -> anyhow::Result<OwnedAgentId> {
        let type_id = source_agent_id
            .agent_id
            .type_id()
            .ok_or_else(|| anyhow!("Agent {source_agent_id} has no agent type to fork"))?;
        let target_agent_id = AgentId::random(type_id);
        self.fork_worker_to(source_agent_id, &target_agent_id, oplog_index)
            .await
    }

    #[tracing::instrument(level = "info", skip_all, fields(%source_agent_id))]
    async fn fork_worker_never_live(
        &self,
        source_agent_id: &OwnedAgentId,
        oplog_index: OplogIndex,
    ) -> anyhow::Result<OwnedAgentId> {
        let type_id = source_agent_id
            .agent_id
            .type_id()
            .ok_or_else(|| anyhow!("Agent {source_agent_id} has no agent type to fork"))?;
        let target_agent_id = AgentId::random(type_id);
        self.fork_worker_to_with_mark(source_agent_id, &target_agent_id, oplog_index, true)
            .await
    }
}

impl TestWorkerExecutor {
    async fn request_update(
        &self,
        agent_id: &OwnedAgentId,
        mode: AgentUpdateMode,
        target_revision: ComponentRevision,
        disable_wakeup: bool,
        drain: UpdateDrainOptions,
        caller: Caller,
    ) -> anyhow::Result<OplogIndex> {
        let response = self
            .client
            .clone()
            .update_worker(UpdateWorkerRequest {
                agent_id: Some(agent_id.agent_id.into()),
                environment_id: Some(agent_id.environment_id.into()),
                target_revision: target_revision.into(),
                mode: UpdateMode::from(mode).into(),
                auth_ctx: Some(self.auth_ctx().into()),
                disable_wakeup,
                caller: Some(caller.into()),
                expected_fingerprint: None,
                drain_timeout_nanos: drain.timeout_nanos,
                cancel_in_flight: drain.cancel_in_flight,
            })
            .await?
            .into_inner();

        match response.result {
            Some(update_worker_response::Result::Success(index)) => Ok(OplogIndex::from_u64(index)),
            Some(update_worker_response::Result::Failure(error)) => {
                let message = format!("Failed to update worker: {error:?}");
                Err(anyhow::Error::new(
                    WorkerExecutorError::try_from(error).map_err(anyhow::Error::msg)?,
                )
                .context(message))
            }
            _ => Err(anyhow!("Failed to update worker: unknown error")),
        }
    }

    /// Reads the file at `path` of the agent in `mode` and gives where the read found it.
    #[tracing::instrument(level = "info", skip_all, fields(%agent_id, path, ?mode))]
    /// Lists the node at `path` of the agent in `mode`, and gives where the listing found the
    /// files. A path that names nothing gives no nodes. A worker error of a failed listing is
    /// typed, and a file read error, such as `FilesNotReconstructible`, is a `FileReadError`.
    pub async fn list_files_in_mode(
        &self,
        agent_id: &OwnedAgentId,
        path: &str,
        mode: FileReadMode,
    ) -> anyhow::Result<(FileReadSource, Vec<AgentFileSystemNode>)> {
        let response = self
            .client
            .clone()
            .get_file_system_node(GetFileSystemNodeRequest {
                agent_id: Some(agent_id.agent_id.into()),
                path: path.to_string(),
                environment_id: Some(agent_id.environment_id.into()),
                component_owner_account_id: Some(self.context.account_id.into()),
                auth_ctx: Some(self.auth_ctx().into()),
                caller: Some(Caller::anonymous().into()),
                mode: golem_api_grpc::proto::golem::worker::FileReadMode::from(mode) as i32,
            })
            .await?
            .into_inner();
        let source = || {
            response
                .source
                .ok_or(FileReadError::InvalidResponse)
                .and_then(FileReadSource::try_from)
                .map_err(|error| anyhow!("Invalid listing source: {error}"))
        };
        let convert = |node: golem_api_grpc::proto::golem::worker::FileSystemNode| {
            ComponentFileSystemNode::try_from(node)
                .map(AgentFileSystemNode::from)
                .map_err(|_| anyhow!("Failed to convert node"))
        };
        match response.result.clone() {
            Some(workerexecutor::v1::get_file_system_node_response::Result::DirSuccess(data)) => {
                let nodes = data
                    .nodes
                    .into_iter()
                    .map(convert)
                    .collect::<Result<Vec<_>, _>>()?;
                Ok((source()?, nodes))
            }
            Some(workerexecutor::v1::get_file_system_node_response::Result::FileSuccess(data)) => {
                let node = convert(data.file.ok_or(anyhow!("Missing file data in response"))?)?;
                Ok((source()?, vec![node]))
            }
            Some(workerexecutor::v1::get_file_system_node_response::Result::NotFound(_)) => {
                Ok((source()?, Vec::new()))
            }
            Some(workerexecutor::v1::get_file_system_node_response::Result::Failure(error)) => {
                let message = format!("Error getting file system node: {error:?}");
                Err(anyhow::Error::new(
                    WorkerExecutorError::try_from(error).map_err(anyhow::Error::msg)?,
                )
                .context(message))
            }
            Some(workerexecutor::v1::get_file_system_node_response::Result::ReadError(error)) => {
                Err(anyhow::Error::new(
                    FileReadError::try_from(error).unwrap_or(FileReadError::InvalidResponse),
                ))
            }
            None => Err(anyhow!(
                "No response from golem-worker-executor list-directory call"
            )),
        }
    }

    pub async fn read_file_in_mode(
        &self,
        agent_id: &OwnedAgentId,
        path: &str,
        mode: FileReadMode,
    ) -> anyhow::Result<(FileReadSource, Bytes)> {
        let mut stream = self
            .client
            .clone()
            .get_file_contents(GetFileContentsRequest {
                target: Some(ProtoAgentTarget {
                    target: Some(agent_target::Target::Id(agent_id.agent_id.into())),
                }),
                component_id: None,
                file_path: path.to_string(),
                environment_id: Some(agent_id.environment_id.into()),
                component_owner_account_id: Some(self.context.account_id.into()),
                auth_ctx: Some(self.auth_ctx().into()),
                caller: Some(Caller::anonymous().into()),
                selection: Some(FileByteSelection::Full.into()),
                mode: golem_api_grpc::proto::golem::worker::FileReadMode::from(mode) as i32,
            })
            .await?
            .into_inner();

        let mut bytes = Vec::new();
        let mut expected = None;
        let mut source = None;
        while let Some(chunk) = stream.message().await? {
            match chunk.result {
                Some(workerexecutor::v1::get_file_contents_response::Result::Success(data)) => {
                    if expected.is_none() || data.len() > 64 * 1024 {
                        return Err(anyhow!("Invalid body before header or oversized chunk"));
                    }
                    bytes.extend_from_slice(&data);
                }
                Some(workerexecutor::v1::get_file_contents_response::Result::Header(header)) => {
                    if expected.is_some() {
                        return Err(anyhow!("Duplicate header from get_file_contents"));
                    }
                    source = Some(
                        header
                            .source
                            .ok_or(FileReadError::InvalidResponse)
                            .and_then(FileReadSource::try_from)
                            .map_err(|error| anyhow!("Invalid file read source: {error}"))?,
                    );
                    let head = FileReadHead::try_from(header)
                        .map_err(|error| anyhow!("Invalid file metadata: {error}"))?;
                    match head {
                        FileReadHead::File(metadata) => {
                            metadata
                                .validate_for(FileByteSelection::Full)
                                .map_err(|error| anyhow!("Invalid file metadata: {error}"))?;
                            expected = Some(match metadata.selection {
                                FileReadExtent::Selected { length, .. } => length,
                                FileReadExtent::Unsatisfiable => 0,
                            });
                        }
                        other => return Err(anyhow!("Unexpected file head: {other:?}")),
                    }
                }
                Some(workerexecutor::v1::get_file_contents_response::Result::Failure(err)) => {
                    let message = format!("Error from get_file_contents: {err:?}");
                    return Err(anyhow::Error::new(
                        WorkerExecutorError::try_from(err).map_err(anyhow::Error::msg)?,
                    )
                    .context(message));
                }
                Some(workerexecutor::v1::get_file_contents_response::Result::ReadFailure(err)) => {
                    let err = golem_api_grpc::proto::golem::worker::FileReadError::try_from(err)?;
                    return Err(anyhow!(
                        "File read error from get_file_contents: {}",
                        err.as_str_name()
                    ));
                }
                None => {
                    return Err(anyhow!("Unexpected response from get_file_contents"));
                }
            }
        }
        let (expected, source) = expected
            .zip(source)
            .ok_or_else(|| anyhow!("Missing header from get_file_contents"))?;
        if bytes.len() as u64 != expected {
            return Err(anyhow!(
                "Wrong file body length: expected {expected}, got {}",
                bytes.len()
            ));
        }
        Ok((source, Bytes::from(bytes)))
    }

    /// Deletes the recorded incarnation without looking up its metadata again. This also
    /// permits joining or retrying deletion after its durable state has been removed.
    pub async fn delete_worker_with_fingerprint(
        &self,
        agent_id: &OwnedAgentId,
        fingerprint: golem_common::model::AgentFingerprint,
    ) -> anyhow::Result<()> {
        let response = self
            .client
            .clone()
            .delete_worker(DeleteWorkerRequest {
                agent_id: Some(agent_id.agent_id.into()),
                environment_id: Some(agent_id.environment_id.into()),
                auth_ctx: Some(self.auth_ctx().into()),
                caller: Some(Caller::anonymous().into()),
                expected_fingerprint: Some(fingerprint.0.into()),
            })
            .await?
            .into_inner();

        match response.result {
            Some(delete_worker_response::Result::Success(_)) => Ok(()),
            Some(delete_worker_response::Result::Failure(error)) => {
                Err(anyhow!("Failed to delete worker: {error:?}"))
            }
            _ => Err(anyhow!("Failed to delete worker: unknown error")),
        }
    }

    /// The request that creates the keyed agent of `key`, which the component implements, in the
    /// test's default environment, and returns an existing one as it is. Tests that drive the
    /// creation RPCs directly change its fields.
    pub fn create_keyed_worker_request(
        &self,
        component_id: &ComponentId,
        key: &ParsedAgentKey,
    ) -> anyhow::Result<CreateWorkerRequest> {
        Ok(CreateWorkerRequest {
            ancestors: Default::default(),
            constructor: Some(proto_agent_key(key)?),
            unkeyed_id: None,
            component_id: Some((*component_id).into()),
            component_owner_account_id: Some(self.context.account_id.into()),
            environment_id: Some(self.context.default_environment_id.into()),
            env: HashMap::new(),
            config: Vec::new(),
            ignore_already_existing: true,
            auth_ctx: Some(self.auth_ctx().into()),
            caller: Some(Caller::anonymous().into()),
            invocation_context: None,
            idempotency_key: None,
            freshness_disposition: 0,
            invocation: None,
        })
    }

    /// Sends `request` to `create_worker` as it is. A success gives its success record, a
    /// failure its typed error. Fails when the response has no result.
    pub async fn send_create_worker(
        &self,
        request: CreateWorkerRequest,
    ) -> anyhow::Result<Result<CreateWorkerSuccessResponse, WorkerExecutorError>> {
        create_worker_outcome(
            "create_worker",
            self.client
                .clone()
                .create_worker(request)
                .await?
                .into_inner(),
        )
    }

    /// As [`TestWorkerExecutor::send_create_worker`], for `prepare_worker`.
    pub async fn send_prepare_worker(
        &self,
        request: CreateWorkerRequest,
    ) -> anyhow::Result<Result<CreateWorkerSuccessResponse, WorkerExecutorError>> {
        create_worker_outcome(
            "prepare_worker",
            self.client
                .clone()
                .prepare_worker(request)
                .await?
                .into_inner(),
        )
    }

    /// Creates an agent without a key from `constructor`, with the `env` overrides, as the worker
    /// service does after it issued the ID. `agent_id` must carry the type tag of the
    /// constructor's agent type; without it the agent gets a fresh ID.
    pub async fn create_unkeyed_agent(
        &self,
        component_id: &ComponentId,
        agent_id: Option<&AgentId>,
        constructor: ParsedAgentKey,
        env: HashMap<String, String>,
    ) -> anyhow::Result<OwnedAgentId> {
        let latest_revision = self.get_latest_component_revision(component_id).await?;
        let agent_id = match agent_id {
            Some(agent_id) => *agent_id,
            None => AgentId::random(local_type_id(
                latest_revision.environment_id,
                &constructor.agent_type,
            )),
        };
        let response = self
            .client
            .clone()
            .create_worker(CreateWorkerRequest {
                ancestors: Default::default(),
                constructor: Some(proto_agent_key(&constructor)?),
                unkeyed_id: Some(agent_id.into()),
                component_id: Some((*component_id).into()),
                component_owner_account_id: Some(latest_revision.account_id.into()),
                environment_id: Some(latest_revision.environment_id.into()),
                env,
                config: Vec::new(),
                ignore_already_existing: false,
                auth_ctx: Some(self.auth_ctx().into()),
                caller: Some(Caller::anonymous().into()),
                invocation_context: None,
                idempotency_key: None,
                freshness_disposition: 0,
                invocation: None,
            })
            .await?
            .into_inner();
        match response.result {
            None => Err(anyhow!("No response from create_worker")),
            Some(create_worker_response::Result::Success(success)) => {
                result_agent_id(latest_revision.environment_id, success.agent_id)
            }
            Some(create_worker_response::Result::Failure(error)) => {
                let error: WorkerExecutorError = error
                    .try_into()
                    .map_err(|e| anyhow!("Failed converting error: {e}"))?;
                Err(anyhow!("Error creating agent {agent_id}: {error}"))
            }
        }
    }

    /// Forks the agent at `oplog_index` into the agent `target_agent_id` of the same environment,
    /// as the worker service does after it issued the target ID. Repeating a fork with the same
    /// target is a retry of the same request.
    pub async fn fork_worker_to(
        &self,
        source_agent_id: &OwnedAgentId,
        target_agent_id: &AgentId,
        oplog_index: OplogIndex,
    ) -> anyhow::Result<OwnedAgentId> {
        self.fork_worker_to_with_mark(source_agent_id, target_agent_id, oplog_index, false)
            .await
    }

    /// Forks the source into `target_agent_id`, as [`Self::fork_worker_to`] does. With
    /// `never_live`, the target is a never-live sandbox fork.
    pub async fn fork_worker_to_with_mark(
        &self,
        source_agent_id: &OwnedAgentId,
        target_agent_id: &AgentId,
        oplog_index: OplogIndex,
        never_live: bool,
    ) -> anyhow::Result<OwnedAgentId> {
        let target_agent_id = OwnedAgentId::new(source_agent_id.environment_id, target_agent_id);
        let response = self
            .client
            .clone()
            .fork_worker(ForkWorkerRequest {
                source_agent_id: Some(source_agent_id.agent_id.into()),
                target_agent_id: Some(target_agent_id.agent_id.into()),
                oplog_index_cutoff: oplog_index.into(),
                environment_id: Some(source_agent_id.environment_id.into()),
                component_owner_account_id: Some(self.context.account_id.into()),
                component_owner_account_email: "test@golem".to_string(),
                auth_ctx: Some(self.auth_ctx().into()),
                caller: Some(Caller::anonymous().into()),
                expected_fingerprint: None,
                never_live,
            })
            .await?
            .into_inner();

        match response.result {
            Some(workerexecutor::v1::fork_worker_response::Result::Success(_)) => {
                Ok(target_agent_id)
            }
            Some(workerexecutor::v1::fork_worker_response::Result::Failure(error)) => {
                let message = format!("Error forking worker: {error:?}");
                Err(anyhow::Error::new(
                    WorkerExecutorError::try_from(error).map_err(anyhow::Error::msg)?,
                )
                .context(message))
            }
            None => Err(anyhow!(
                "No response from golem-worker-executor fork-worker call"
            )),
        }
    }
}

struct GrpcWorkerLogEventStream(Streaming<LogEvent>);

#[async_trait::async_trait]
impl WorkerLogEventStream for GrpcWorkerLogEventStream {
    async fn message(&mut self) -> anyhow::Result<Option<LogEvent>> {
        self.0
            .message()
            .await
            .map_err(|e| anyhow!("Failed to receive log event: {e}"))
    }
}

fn parse_provision_config_from_cached_analysis(
    cached_analysis: &CachedAnalysis,
    agent_type_name: &AgentTypeName,
    config: Vec<ConfigBindingDto>,
) -> anyhow::Result<ConfigBindings> {
    let agent_type = cached_analysis
        .agent_types
        .iter()
        .find(|agent_type| &agent_type.type_name == agent_type_name)
        .ok_or_else(|| anyhow!("Agent type {agent_type_name} not found in cached analysis"))?;

    parse_provision_config_from_agent_type_schema(agent_type, agent_type_name, config)
}

fn parse_provision_config_from_component_metadata(
    component_metadata: &golem_common::model::component_metadata::ComponentMetadata,
    agent_type_name: &AgentTypeName,
    config: Vec<ConfigBindingDto>,
) -> anyhow::Result<ConfigBindings> {
    let agent_type = component_metadata
        .find_agent_type_by_name_ref(agent_type_name)
        .ok_or_else(|| anyhow!("Agent type {agent_type_name} not found in component metadata"))?;

    parse_provision_config_from_agent_type_schema(agent_type, agent_type_name, config)
}

fn parse_provision_config_from_agent_type_schema(
    agent_type: &AgentTypeSchema,
    agent_type_name: &AgentTypeName,
    config: Vec<ConfigBindingDto>,
) -> anyhow::Result<ConfigBindings> {
    let mut origins = HashMap::new();
    let mut entries = config
        .into_iter()
        .map(|entry| {
            let declaration = agent_type
                .config
                .iter()
                .find(|c| c.path == entry.path)
                .ok_or_else(|| {
                    anyhow!(
                        "Agent type {agent_type_name} does not declare config {}",
                        entry.path.join(".")
                    )
                })?;

            let graph = SchemaGraph {
                defs: agent_type.schema.defs.clone(),
                root: declaration.value_type.clone(),
            };

            let schema_value: SchemaValue = from_json_value(&graph, &graph.root, &entry.value.0)
                .map_err(|err| {
                    anyhow!(
                        "config value for path {} is not a valid schema value: {err}",
                        entry.path.join(".")
                    )
                })?;

            validate_value(&graph, &graph.root, &schema_value).map_err(|errors| {
                anyhow!(
                    "config value for path {} does not match expected schema: [{}]",
                    entry.path.join("."),
                    errors
                        .iter()
                        .map(|e| e.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })?;

            origins.insert(entry.path.clone(), entry.origins.unwrap_or_default());
            Ok(TypedAgentConfigEntry {
                path: entry.path,
                value: TypedSchemaValue::new(graph, schema_value),
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let schema = golem_common::schema::config::ConfigSchema::from_declarations(
        &agent_type.schema,
        &agent_type.config,
        &golem_common::schema::config::ConfigOrigin {
            file: agent_type_name.0.clone().into(),
            path: vec!["config".into()],
            layer: "code".into(),
            package: None,
        },
    )?;
    schema.apply_missing_defaults(&mut entries);
    Ok(entries
        .into_iter()
        .map(|entry| ConfigBinding {
            origins: origins.remove(&entry.path).unwrap_or_default(),
            ..ConfigBinding::from(entry)
        })
        .collect())
}

impl TestWorkerExecutor {
    /// Reads the whole oplog from `from` page by page, with each omitted entry read in full.
    async fn read_full_oplog(
        &self,
        agent_id: &OwnedAgentId,
        from: OplogIndex,
        claims: ClaimVisibility,
    ) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        let mut result = Vec::new();
        let mut cursor = None;

        loop {
            let chunk = self
                .client
                .clone()
                .get_oplog(workerexecutor::v1::GetOplogRequest {
                    agent_id: Some(agent_id.agent_id.into()),
                    environment_id: Some(agent_id.environment_id.into()),
                    from_oplog_index: Some(from.into()),
                    cursor,
                    count: 100,
                    auth_ctx: Some(self.auth_ctx().into()),
                    to_oplog_index: None,
                    scan_allowance: None,
                    claims: claims.to_protobuf(),
                    expected_fingerprint: None,
                })
                .await?
                .into_inner();

            if let Some(chunk) = chunk.result {
                match chunk {
                    get_oplog_response::Result::Success(chunk) => {
                        result.extend(
                            self.full_oplog_entries(
                                &agent_id.agent_id,
                                agent_id.environment_id,
                                chunk.entries,
                                claims,
                            )
                            .await?,
                        );
                        match chunk.next {
                            Some(next) => cursor = Some(next),
                            None => break,
                        }
                    }
                    get_oplog_response::Result::Failure(error) => {
                        return Err(oplog_read_failure("Failed to get oplog", error));
                    }
                }
            } else {
                break;
            }
        }

        Ok(result)
    }
}

fn create_worker_outcome(
    rpc: &str,
    response: CreateWorkerResponse,
) -> anyhow::Result<Result<CreateWorkerSuccessResponse, WorkerExecutorError>> {
    match response.result {
        None => Err(anyhow!("{rpc} returned no result")),
        Some(create_worker_response::Result::Success(success)) => Ok(Ok(success)),
        Some(create_worker_response::Result::Failure(error)) => Ok(Err(
            WorkerExecutorError::try_from(error).map_err(anyhow::Error::msg)?,
        )),
    }
}
