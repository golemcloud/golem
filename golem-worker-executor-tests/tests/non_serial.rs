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

//! Agents with `serial = false`. Exercises the `SharedTally` agent of the shared
//! `agent_sdk_rust` component, whose `&self` methods and background work share one agent value.

use crate::Tracing;
use crate::background_work::FlakyHttpServer;
use crate::execution_observations::WorkerObservations;
use crate::fork::start_with_local_resume_and_snapshot_policy;
use async_trait::async_trait;
use futures::StreamExt;
use golem_api_grpc::proto::golem::worker::v1::CompletePromiseRequest;
use golem_api_grpc::proto::golem::worker::{
    AgentInvocationMode, InputStreamItem, InvocationRequest, StreamDirection, StreamEnd,
    StreamTerminalAuthor, input_stream_item, invocation_request, invocation_response,
    invocation_session_result, log_event,
};
use golem_common::base_model::AncestorInvocation;
use golem_common::model::account::AccountId;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::agent::{AgentConfigEntryDto, ParsedAgentKey};
use golem_common::model::agent_secret::{
    AgentSecretId, AgentSecretOwner, AgentSecretReadMode, AgentSecretRevision,
    AgentSecretRevisionSelector, CanonicalAgentSecretPath,
};
use golem_common::model::caller::Caller;
use golem_common::model::card::{CardId, ScopeCard, parse_polymorphic_permission};
use golem_common::model::component::ComponentDto;
use golem_common::model::durable_stream::{
    SessionFailure, StreamRegistrationInvocation, StreamSessionRecord, StreamTerminal,
};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::payload::types::SerializableWebsocketReconstructionPolicy;
use golem_common::model::oplog::public_oplog_entry::EndParams;
use golem_common::model::oplog::{
    HostRequestBlobStoreWriteData, HostRequestKVBucket, HostRequestKVBucketAndKeySizePairs,
    HostRequestKVBucketAndKeys, HostRequestKVBucketKeyAndSize, HostRequestKVCacheKey,
    HostRequestKVCacheKeyAndTtl, HostRequestKVCacheKeyValueAndTtl, HostRequestSecretReveal,
    HostRequestWebsocketConnect, HostResponseSecretRevealed, OplogEntry, OplogIndex,
    PublicAgentInvocation, PublicAttributeValue, PublicOplogEntry, PublicOplogEntryWithIndex,
};
use golem_common::model::quota::{
    EnforcementAction, LeaseEpoch, Reservation, ReserveResult, ResourceConcurrencyLimit,
    ResourceDefinitionId, ResourceLimit, ResourceName,
};
use golem_common::model::{AgentFingerprint, AgentId, AgentStatus};
use golem_common::model::{
    IdempotencyKey, InterruptKind, InvocationId, InvocationRequestKey, OwnedAgentId, PromiseId,
    Timestamp,
};
use golem_common::model::{Pod, RoutingTable, ShardEpoch, ShardId};
use golem_common::schema::schema_type::SchemaType;
use golem_common::schema::schema_value::{SecretOwner, SecretValuePayload};
use golem_common::schema::{
    FromSchema, IntoTypedSchemaValue, SchemaGraph, SchemaValue, TypedSchemaValue,
    build_input_record,
};
use golem_common::{agent_key, data_value};
use golem_service_base::clients::shard_manager::{
    BatchRenewalEntry, ExecutorEndpoint, QuotaError, ShardLease, ShardLeaseError, ShardManager,
    ShardManagerError, ShardRegistration,
};
use golem_service_base::custom_api::AgentWebhookId;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::AgentDeploymentDetails;
use golem_service_base::model::agent_secret::AgentSecret;
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::quota_lease::{PendingReservation, QuotaLease};
use golem_service_base::storage::blob::{
    BlobMetadata, BlobStorageNamespace, ExistsResult, NormalizedBlobPath,
};
use golem_test_framework::assert_worker_error;
use golem_test_framework::dsl::SETTLE_TIMEOUT;
use golem_test_framework::dsl::TestDsl;
use golem_test_framework::dsl::{
    AgentResult, CALL_TIMEOUT, GATE_TIMEOUT, WorkerLogEventStream, poll_until, within,
};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::{CallRecord, Count, OplogRules, OplogShape, OplogView};
use golem_worker_executor::services::golem_config::{QuotaServiceConfig, SnapshotPolicy};
use golem_worker_executor::services::quota::{GrpcQuotaService, QuotaService};
use golem_worker_executor::services::quota::{LeaseInterest, QuotaAllocation, QuotaSettlement};
use golem_worker_executor::services::resource_limits::{AtomicResourceEntry, ResourceLimits};
use golem_worker_executor::services::rpc::{Rpc, RpcDemand};
use golem_worker_executor::services::{HasPromiseService, UsesAllDeps};
use golem_worker_executor::storage::keyvalue::KeyValueStorageError;
use golem_worker_executor::storage::keyvalue::fault_injecting::{
    FaultInjectingKeyValueStorage, KeyValueStorageFaults,
};
use golem_worker_executor::worker::target::ResolvedTarget;
use golem_worker_executor_test_utils::Teardown;
use golem_worker_executor_test_utils::agent_deployments_service::TestEnvironmentStateService;
use golem_worker_executor_test_utils::component_service_outage::ComponentServiceOutage;
use golem_worker_executor_test_utils::{
    BlobStorageDecorator, BlobStorageInner, EmulatedWorkerService, LastUniqueId,
    PrecompiledComponent, RpcCheckpoint, RpcDecorator, TestContext, TestExecutorOverrides,
    TestWorkerExecutor, WorkerExecutorTestDependencies, WrappedBlobStorage, callers,
    fake_ownership, start, start_with_overrides,
};
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use test_r::{inherit_test_dep, test, timeout};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Notify, Semaphore, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use uuid::Uuid;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("agent_sdk_rust")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_ts")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_go")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_update_v1")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_update_v2")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

#[test]
#[timeout("2m")]
async fn a_completed_sibling_does_not_turn_a_deadline_into_a_lifecycle_stop(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for external_stop in [false, true] {
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                configure: Some(Arc::new(|config| {
                    config.limits.max_invocation_duration = Some(Duration::from_secs(5));
                    config.retry.max_attempts = 1;
                    config.suspend.wait_suspend_grace = Duration::from_secs(300);
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, fixture)
            .store()
            .await?;
        let name = agent_key!(
            "SharedTally",
            format!("deadline-with-result-{external_stop}")
        );
        let id = executor.start_agent(&component.id, name.clone()).await?;
        let worker = executor.active_agent(&id).await.unwrap().primary();
        let waiting = tokio::spawn({
            let executor = executor.clone();
            let component = component.clone();
            let name = name.clone();
            async move {
                executor
                    .invoke_and_await_typed::<u64>(
                        &component,
                        &name,
                        "wait_local",
                        data_value!(11u64),
                    )
                    .await
            }
        });
        wait_for_started(&executor, &id, "wait_local", 1).await?;
        let mut returned = executor
            .gate_next_invocation_finished_append(&id.agent_id)
            .await;
        let completed = tokio::spawn({
            let executor = executor.clone();
            let component = component.clone();
            let name = name.clone();
            async move {
                executor
                    .invoke_and_await_typed::<u64>(&component, &name, "total", data_value!())
                    .await
            }
        });
        returned.entered().await;
        let mut signal = worker.raw_interrupt_for_test();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(10), signal.recv()).await??,
            InterruptKind::Interrupt(_)
        ));
        let mut receipt = if external_stop {
            let receipt = worker
                .set_interrupting(InterruptKind::Interrupt(Timestamp::now_utc()))
                .await?;
            worker.join_accepted_stops_for_test().await?;
            receipt
        } else {
            None
        };
        returned.release();
        assert_eq!(completed.await??, 0);
        let error = tokio::time::timeout(Duration::from_secs(30), waiting)
            .await??
            .expect_err("the waiting sibling must stop");
        if external_stop {
            assert!(
                error.to_string().to_lowercase().contains("interrupt"),
                "{error:#}"
            );
            tokio::time::timeout(Duration::from_secs(30), receipt.as_mut().unwrap().recv())
                .await??;
        } else {
            assert!(
                error.to_string().contains("maximum invocation duration"),
                "{error:#}"
            );
        }
        executor
            .wait_for_status(
                &id,
                if external_stop {
                    AgentStatus::Interrupted
                } else {
                    AgentStatus::Failed
                },
                Duration::from_secs(30),
            )
            .await?;
        let entries = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
        assert_eq!(
            entries
                .iter()
                .any(|entry| matches!(&entry.entry, PublicOplogEntry::Interrupted(_))),
            external_stop
        );
        assert_eq!(entries.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::Error(params) if params.error.contains("maximum invocation duration")
        )), !external_stop);
        if external_stop {
            let completed = entries
                .iter()
                .find_map(|entry| match &entry.entry {
                    PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
                        PublicAgentInvocation::AgentMethodInvocation(call)
                            if call.method_name == "total" =>
                        {
                            Some(call.invocation_id)
                        }
                        _ => None,
                    },
                    _ => None,
                })
                .expect("the completed sibling started");
            assert_eq!(
                entries
                    .iter()
                    .filter(|entry| matches!(&entry.entry,
                        PublicOplogEntry::AgentInvocationSettled(params)
                            if params.invocation_id == completed
                    ))
                    .count(),
                1,
                "the completed sibling settled before the stop"
            );
        }
    }
    Ok(())
}

/// Declares a test of the shared `agent_sdk_rust` guest that runs `scenario` with the given
/// variants.
macro_rules! rust_guest_test {
    ($name:ident, $scenario:ident($($variant:expr),* $(,)?)) => {
        #[test]
        #[timeout("180s")]
        async fn $name(
            last_unique_id: &LastUniqueId,
            deps: &WorkerExecutorTestDependencies,
            #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
            _tracing: &Tracing,
        ) -> anyhow::Result<()> {
            $scenario($($variant,)* last_unique_id, deps, guest).await
        }
    };
}
pub(crate) use rust_guest_test;

/// The interval at which a test polls for an observation that has no notification.
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// A retry delay that keeps a retrying call in its backoff for the rest of the test.
const PARKED_RETRY_DELAY: Duration = Duration::from_secs(30);

/// Declares a test of [`a_held_import_yields_to_a_sibling_and_replays`] for one import and one
/// scenario.
macro_rules! held_import_test {
    ($name:ident, $import:ident, $scenario:ident) => {
        rust_guest_test!(
            $name,
            a_held_import_yields_to_a_sibling_and_replays(
                HeldImport::$import,
                HeldCallScenario::$scenario
            )
        );
    };
}

held_import_test!(agent_type_discovery_live, AllAgentTypes, Live);
held_import_test!(
    agent_type_discovery_pending_restart,
    AllAgentTypes,
    PendingRestart
);
held_import_test!(
    agent_type_discovery_completed_restart,
    AllAgentTypes,
    CompletedRestart
);
held_import_test!(agent_type_discovery_dropped, AllAgentTypes, Dropped);
held_import_test!(agent_type_named_live, AgentTypeByName, Live);
held_import_test!(
    agent_type_named_pending_restart,
    AgentTypeByName,
    PendingRestart
);
held_import_test!(
    agent_type_named_completed_restart,
    AgentTypeByName,
    CompletedRestart
);
held_import_test!(agent_type_named_dropped, AgentTypeByName, Dropped);
held_import_test!(agent_type_by_id_live, AgentTypeOfAgent, Live);
held_import_test!(
    agent_type_by_id_pending_restart,
    AgentTypeOfAgent,
    PendingRestart
);
held_import_test!(
    agent_type_by_id_completed_restart,
    AgentTypeOfAgent,
    CompletedRestart
);
held_import_test!(agent_type_by_id_dropped, AgentTypeOfAgent, Dropped);
held_import_test!(keyed_agent_lookup_live, KeyedLookup, Live);
held_import_test!(
    keyed_agent_lookup_pending_restart,
    KeyedLookup,
    PendingRestart
);
held_import_test!(
    keyed_agent_lookup_completed_restart,
    KeyedLookup,
    CompletedRestart
);
held_import_test!(keyed_agent_lookup_dropped, KeyedLookup, Dropped);
held_import_test!(
    keyed_agent_lookup_end_receipt_live,
    KeyedLookupEndReceipt,
    Live
);
held_import_test!(
    keyed_agent_lookup_end_receipt_pending_restart,
    KeyedLookupEndReceipt,
    PendingRestart
);
held_import_test!(
    keyed_agent_lookup_end_receipt_completed_restart,
    KeyedLookupEndReceipt,
    CompletedRestart
);
held_import_test!(
    keyed_agent_lookup_end_receipt_dropped,
    KeyedLookupEndReceipt,
    Dropped
);
held_import_test!(
    keyed_agent_lookup_missing_end_restart,
    KeyedLookupLostEnd,
    PendingRestart
);
held_import_test!(rpc_upsert_binding_live, RpcUpsert, Live);
held_import_test!(
    rpc_upsert_binding_pending_restart,
    RpcUpsert,
    PendingRestart
);
held_import_test!(
    rpc_upsert_binding_completed_restart,
    RpcUpsert,
    CompletedRestart
);
held_import_test!(rpc_upsert_binding_dropped, RpcUpsert, Dropped);
held_import_test!(rpc_upsert_prelude_live, RpcUpsertPrelude, Live);
held_import_test!(
    rpc_upsert_prelude_pending_restart,
    RpcUpsertPrelude,
    PendingRestart
);
held_import_test!(
    rpc_upsert_prelude_completed_restart,
    RpcUpsertPrelude,
    CompletedRestart
);
held_import_test!(rpc_upsert_prelude_dropped, RpcUpsertPrelude, Dropped);
held_import_test!(
    rpc_upsert_binding_missing_end_restart,
    RpcUpsertLostEnd,
    PendingRestart
);
held_import_test!(rpc_get_by_id_binding_live, RpcGetById, Live);
held_import_test!(
    rpc_get_by_id_binding_pending_restart,
    RpcGetById,
    PendingRestart
);
held_import_test!(
    rpc_get_by_id_binding_completed_restart,
    RpcGetById,
    CompletedRestart
);
held_import_test!(rpc_get_by_id_binding_dropped, RpcGetById, Dropped);
held_import_test!(rpc_bind_self_binding_live, RpcBindSelf, Live);
held_import_test!(
    rpc_bind_self_binding_pending_restart,
    RpcBindSelf,
    PendingRestart
);
held_import_test!(
    rpc_bind_self_binding_completed_restart,
    RpcBindSelf,
    CompletedRestart
);
held_import_test!(rpc_bind_self_binding_dropped, RpcBindSelf, Dropped);
held_import_test!(
    rpc_bind_self_binding_missing_end_restart,
    RpcBindSelfLostEnd,
    PendingRestart
);
held_import_test!(api_resolve_component_live, ApiResolveComponentId, Live);
held_import_test!(
    api_resolve_component_pending_restart,
    ApiResolveComponentId,
    PendingRestart
);
held_import_test!(
    api_resolve_component_completed_restart,
    ApiResolveComponentId,
    CompletedRestart
);
held_import_test!(
    api_resolve_component_dropped,
    ApiResolveComponentId,
    Dropped
);
held_import_test!(api_self_metadata_live, ApiSelfMetadata, Live);
held_import_test!(
    api_self_metadata_pending_restart,
    ApiSelfMetadata,
    PendingRestart
);
held_import_test!(
    api_self_metadata_completed_restart,
    ApiSelfMetadata,
    CompletedRestart
);
held_import_test!(api_self_metadata_dropped, ApiSelfMetadata, Dropped);
held_import_test!(api_agent_metadata_live, ApiAgentMetadata, Live);
held_import_test!(
    api_agent_metadata_pending_restart,
    ApiAgentMetadata,
    PendingRestart
);
held_import_test!(
    api_agent_metadata_completed_restart,
    ApiAgentMetadata,
    CompletedRestart
);
held_import_test!(api_agent_metadata_dropped, ApiAgentMetadata, Dropped);
held_import_test!(api_get_agents_next_live, ApiGetAgentsNext, Live);
held_import_test!(
    api_get_agents_next_pending_restart,
    ApiGetAgentsNext,
    PendingRestart
);
held_import_test!(
    api_get_agents_next_completed_restart,
    ApiGetAgentsNext,
    CompletedRestart
);
held_import_test!(api_get_agents_next_dropped, ApiGetAgentsNext, Dropped);
held_import_test!(api_get_oplog_next_live, ApiGetOplogNext, Live);
held_import_test!(
    api_get_oplog_next_pending_restart,
    ApiGetOplogNext,
    PendingRestart
);
held_import_test!(
    api_get_oplog_next_completed_restart,
    ApiGetOplogNext,
    CompletedRestart
);
held_import_test!(api_get_oplog_next_dropped, ApiGetOplogNext, Dropped);
held_import_test!(api_search_oplog_next_live, ApiSearchOplogNext, Live);
held_import_test!(
    api_search_oplog_next_pending_restart,
    ApiSearchOplogNext,
    PendingRestart
);
held_import_test!(
    api_search_oplog_next_completed_restart,
    ApiSearchOplogNext,
    CompletedRestart
);
held_import_test!(api_search_oplog_next_dropped, ApiSearchOplogNext, Dropped);
held_import_test!(api_enrich_oplog_live, ApiEnrichOplogEntries, Live);
held_import_test!(
    api_enrich_oplog_pending_restart,
    ApiEnrichOplogEntries,
    PendingRestart
);
held_import_test!(
    api_enrich_oplog_completed_restart,
    ApiEnrichOplogEntries,
    CompletedRestart
);
held_import_test!(api_enrich_oplog_dropped, ApiEnrichOplogEntries, Dropped);
held_import_test!(
    durable_stream_reader_open_live,
    DurableStreamReaderOpen,
    Live
);
held_import_test!(
    durable_stream_reader_open_pending_restart,
    DurableStreamReaderOpen,
    PendingRestart
);
held_import_test!(
    durable_stream_reader_open_completed_restart,
    DurableStreamReaderOpen,
    CompletedRestart
);
held_import_test!(
    durable_stream_reader_open_dropped,
    DurableStreamReaderOpen,
    Dropped
);
held_import_test!(
    durable_stream_writer_open_live,
    DurableStreamWriterOpen,
    Live
);
held_import_test!(
    durable_stream_writer_open_pending_restart,
    DurableStreamWriterOpen,
    PendingRestart
);
held_import_test!(
    durable_stream_writer_open_completed_restart,
    DurableStreamWriterOpen,
    CompletedRestart
);
held_import_test!(
    durable_stream_writer_open_dropped,
    DurableStreamWriterOpen,
    Dropped
);
held_import_test!(tool_get_all_tools_live, ToolGetAllTools, Live);
held_import_test!(
    tool_get_all_tools_pending_restart,
    ToolGetAllTools,
    PendingRestart
);
held_import_test!(
    tool_get_all_tools_completed_restart,
    ToolGetAllTools,
    CompletedRestart
);
held_import_test!(tool_get_all_tools_dropped, ToolGetAllTools, Dropped);
held_import_test!(tool_get_tool_live, ToolGetTool, Live);
held_import_test!(tool_get_tool_pending_restart, ToolGetTool, PendingRestart);
held_import_test!(
    tool_get_tool_completed_restart,
    ToolGetTool,
    CompletedRestart
);
held_import_test!(tool_get_tool_dropped, ToolGetTool, Dropped);
held_import_test!(tool_create_stdin_live, ToolCreateStdin, Live);
held_import_test!(
    tool_create_stdin_pending_restart,
    ToolCreateStdin,
    PendingRestart
);
held_import_test!(
    tool_create_stdin_completed_restart,
    ToolCreateStdin,
    CompletedRestart
);
held_import_test!(tool_create_stdin_dropped, ToolCreateStdin, Dropped);
held_import_test!(tool_create_output_live, ToolCreateOutput, Live);
held_import_test!(
    tool_create_output_pending_restart,
    ToolCreateOutput,
    PendingRestart
);
held_import_test!(
    tool_create_output_completed_restart,
    ToolCreateOutput,
    CompletedRestart
);
held_import_test!(tool_create_output_dropped, ToolCreateOutput, Dropped);

#[derive(Default)]
struct UpsertDemands {
    acquired: AtomicUsize,
    dropped: Arc<AtomicUsize>,
}

struct ObservedUpsertDemand {
    inner: Box<dyn RpcDemand>,
    dropped: Arc<AtomicUsize>,
}

impl RpcDemand for ObservedUpsertDemand {
    fn fingerprint(&self) -> AgentFingerprint {
        self.inner.fingerprint()
    }
}

impl Drop for ObservedUpsertDemand {
    fn drop(&mut self) {
        self.dropped.fetch_add(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl RpcDecorator for UpsertDemands {
    async fn create_and_initialize(
        &self,
        inner: &dyn Rpc,
        target: ResolvedTarget,
        exclusive: bool,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        idempotency_key: IdempotencyKey,
    ) -> Result<Box<dyn RpcDemand>, WorkerExecutorError> {
        assert!(!exclusive, "upsert must not require an absent keyed agent");
        let inner = inner
            .create_and_initialize(
                target,
                exclusive,
                self_created_by,
                self_agent_id,
                self_env,
                self_stack,
                caller,
                ancestors,
                config,
                auth_ctx,
                idempotency_key,
            )
            .await?;
        self.acquired.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(ObservedUpsertDemand {
            inner,
            dropped: self.dropped.clone(),
        }))
    }
}

#[test]
#[timeout("180s")]
async fn rpc_upsert_waits_for_target_initialization(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    rpc_upsert_initialization_scenario(false, last_unique_id, deps, guest).await
}

#[test]
#[timeout("180s")]
async fn rpc_upsert_dropped_waiter_releases_actual_demand(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    rpc_upsert_initialization_scenario(true, last_unique_id, deps, guest).await
}

async fn rpc_upsert_initialization_scenario(
    dropping: bool,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    guest: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let demands = Arc::new(UpsertDemands::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_rpc: Some(demands.clone().wrap_rpc()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, guest)
        .store()
        .await?;
    let parent = agent_key!("SharedTally", context.redis_prefix());
    let parent = executor.start_agent(&component.id, parent).await?;
    let child_key = agent_key!("SharedTally", format!("{}-new", context.redis_prefix()));
    let child = executor.keyed_agent_id(context.default_environment_id, &child_key)?;
    let cancel: Option<PromiseId> = if dropping {
        Some(
            executor
                .invoke_and_await_agent_by_id(
                    &component,
                    &parent,
                    None,
                    "create_release",
                    data_value!(),
                )
                .await?
                .into_typed()?,
        )
    } else {
        None
    };
    let mut gate = executor
        .gate_next_agent_initialization_enqueue(&child.agent_id)
        .await;
    let mut output = executor.make_worker_log_event_stream(&parent).await?;
    let key = IdempotencyKey::fresh();
    let args = data_value!(
        cancel.clone(),
        "rpc-upsert-new".to_string(),
        golem_schema::AgentId::new(parent.agent_id.as_uuid())
    );
    let request = executor
        .invocation(&component, "discover_agent_types_with_progress")
        .on_agent(&parent)
        .with_component_id()
        .input(args.clone())?
        .idempotency_key(&key)
        .with_request_key()
        .mode(AgentInvocationMode::Schedule)
        .build()?;
    executor.invoke_agent_session(request).await?;
    within(
        GATE_TIMEOUT,
        "target initialization enqueue",
        gate.entered(),
    )
    .await?;
    output
        .wait_for_stdout(
            "agent-type discovery sibling task progressed\n",
            GATE_TIMEOUT,
        )
        .await?;
    assert_eq!(
        within(
            GATE_TIMEOUT,
            "sibling invocation while the target initializes",
            executor.invoke_and_await_agent_by_id(
                &component,
                &parent,
                None,
                "add_when_released",
                data_value!(Option::<PromiseId>::None, 23u64),
            ),
        )
        .await??
        .into_typed::<u64>()?,
        23
    );
    let history = executor.get_oplog(&parent, OplogIndex::INITIAL).await?;
    let starts = history.starts_of("golem::rpc::wasm-rpc::upsert");
    assert_eq!(starts.len(), 1);
    let start = starts[0].oplog_index;
    assert!(
        history.call(start).ends.is_empty(),
        "upsert must await initialization"
    );
    assert_eq!(demands.acquired.load(Ordering::SeqCst), 0);
    if let Some(cancel) = cancel {
        executor
            .complete_promise(&component.environment_id, &cancel, vec![])
            .await?;
        output
            .wait_for_stdout("agent-type discovery future dropped\n", GATE_TIMEOUT)
            .await?;
        let result: Option<Vec<String>> = within(
            GATE_TIMEOUT,
            "dropped upsert returns before target initialization",
            executor.invoke_and_await_agent_by_id(
                &component,
                &parent,
                Some(&key),
                "discover_agent_types_with_progress",
                args.clone(),
            ),
        )
        .await??
        .into_typed()?;
        assert_eq!(result, None);
        assert_eq!(demands.acquired.load(Ordering::SeqCst), 0);
    }
    gate.release();
    let result: Option<Vec<String>> = within(
        GATE_TIMEOUT,
        "upsert completion after target initialization",
        executor.invoke_and_await_agent_by_id(
            &component,
            &parent,
            Some(&key),
            "discover_agent_types_with_progress",
            args,
        ),
    )
    .await??
    .into_typed()?;
    assert_eq!(
        result,
        (!dropping).then(|| vec![child.agent_id.as_uuid().to_string()])
    );
    executor
        .wait_for_status(&parent, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    poll_until(
        GATE_TIMEOUT,
        POLL_INTERVAL,
        "actual RPC demand release",
        || async {
            let dropped = demands.dropped.load(Ordering::SeqCst);
            Ok(if dropped == 1 {
                Ok(())
            } else {
                Err(format!("{dropped} demands dropped"))
            })
        },
    )
    .await?;
    assert_eq!(demands.acquired.load(Ordering::SeqCst), 1);
    let history = executor.get_oplog(&parent, OplogIndex::INITIAL).await?;
    let call = history.call(start);
    assert_eq!(call.ends.len(), 1);
    assert_eq!(call.deliveries.len(), usize::from(!dropping));
    assert_eq!(call.discards.len(), usize::from(dropping));
    assert!(call.cancellations.is_empty());
    Ok(())
}

/// What happens to a host call while the test holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeldCallScenario {
    /// The call completes on the running executor.
    Live,
    /// The executor restarts while the call is held; the call completes after reconstruction.
    PendingRestart,
    /// The call completes, then the executor restarts and replays it.
    CompletedRestart,
    /// The guest drops the future of the held call; the call completes as retained work.
    Dropped,
}

impl HeldCallScenario {
    fn drops_the_call(self) -> bool {
        self == Self::Dropped
    }

    fn restarts_while_pending(self) -> bool {
        self == Self::PendingRestart
    }

    /// Whether the executor restarts after the call completed and replays its history.
    fn replays_completed_history(self) -> bool {
        matches!(self, Self::CompletedRestart | Self::Dropped)
    }

    /// The live attempts of a call held before its effect: a restart while it is held makes the
    /// recovered call attempt the effect again.
    fn live_attempts(self) -> usize {
        1 + usize::from(self.restarts_while_pending())
    }

    async fn restart_if_pending(
        self,
        executor: TestWorkerExecutor,
    ) -> anyhow::Result<TestWorkerExecutor> {
        if self.restarts_while_pending() {
            executor.restart(Teardown::Drop).await
        } else {
            Ok(executor)
        }
    }
}

/// How a held-call scenario addresses its agent after starting it.
#[derive(Clone, Copy)]
enum Addressing {
    ById,
    ByKey,
}

/// The `SharedTally` agent of a held-call scenario.
struct HeldCallAgent {
    component: ComponentDto,
    key: ParsedAgentKey,
    id: OwnedAgentId,
    addressing: Addressing,
    /// The prefix of the guest's progress lines, such as `oplog commit`.
    progress: &'static str,
}

impl HeldCallAgent {
    async fn start(
        executor: &TestWorkerExecutor,
        context: &TestContext,
        guest: &PrecompiledComponent,
        component_name: Option<&str>,
        addressing: Addressing,
        progress: &'static str,
    ) -> anyhow::Result<Self> {
        let component = executor.component_dep(&context.default_environment_id, guest);
        let component = match component_name {
            Some(name) => component.name(name),
            None => component,
        }
        .store()
        .await?;
        let key = agent_key!("SharedTally", context.redis_prefix());
        let id = executor.start_agent(&component.id, key.clone()).await?;
        Ok(Self {
            component,
            key,
            id,
            addressing,
            progress,
        })
    }

    async fn create_release(&self, executor: &TestWorkerExecutor) -> anyhow::Result<PromiseId> {
        executor
            .invoke_and_await_typed(&self.component, &self.key, "create_release", data_value!())
            .await
    }

    /// The promise whose completion makes the guest drop its held call, in the scenario that
    /// drops it.
    async fn cancel_promise(
        &self,
        executor: &TestWorkerExecutor,
        scenario: HeldCallScenario,
    ) -> anyhow::Result<Option<PromiseId>> {
        if scenario.drops_the_call() {
            Ok(Some(self.create_release(executor).await?))
        } else {
            Ok(None)
        }
    }

    /// Schedules `method` without waiting for its result.
    async fn schedule(
        &self,
        executor: &TestWorkerExecutor,
        key: &IdempotencyKey,
        method: &str,
        args: TypedSchemaValue,
    ) -> anyhow::Result<()> {
        let request = executor
            .invocation(&self.component, method)
            .on_agent(&self.id)
            .with_component_id()
            .input(args)?
            .idempotency_key(key)
            .with_request_key()
            .mode(AgentInvocationMode::Schedule)
            .build()?;
        executor.invoke_agent_session(request).await?;
        Ok(())
    }

    async fn invoke<T: FromSchema + Send>(
        &self,
        executor: &TestWorkerExecutor,
        key: Option<&IdempotencyKey>,
        method: &str,
        args: TypedSchemaValue,
    ) -> anyhow::Result<T> {
        match (self.addressing, key) {
            (Addressing::ById, key) => executor
                .invoke_and_await_agent_by_id(&self.component, &self.id, key, method, args)
                .await?
                .into_typed(),
            (Addressing::ByKey, Some(key)) => {
                executor
                    .invoke_and_await_typed_with_key(&self.component, &self.key, key, method, args)
                    .await
            }
            (Addressing::ByKey, None) => {
                executor
                    .invoke_and_await_typed(&self.component, &self.key, method, args)
                    .await
            }
        }
    }

    async fn wait_for_sibling_task(
        &self,
        output: &mut impl WorkerLogEventStream,
    ) -> anyhow::Result<()> {
        output
            .wait_for_stdout(
                &format!("{} sibling task progressed\n", self.progress),
                GATE_TIMEOUT,
            )
            .await
    }

    /// Checks that a sibling invocation runs to its result while the call is held.
    async fn assert_sibling_invocation_progresses(
        &self,
        executor: &TestWorkerExecutor,
        amount: u64,
    ) -> anyhow::Result<()> {
        let total: u64 = within(
            GATE_TIMEOUT,
            format!("a sibling invocation while the {} is held", self.progress),
            self.invoke(
                executor,
                None,
                "add_when_released",
                data_value!(Option::<PromiseId>::None, amount),
            ),
        )
        .await??;
        assert_eq!(
            total, amount,
            "the sibling invocation adds while the call is held"
        );
        Ok(())
    }

    /// Completes `cancel`, so the guest drops the future of its held call, and returns the
    /// result of the invocation under `key`.
    async fn drop_held_call<T: FromSchema + Send>(
        &self,
        executor: &TestWorkerExecutor,
        output: &mut impl WorkerLogEventStream,
        cancel: &PromiseId,
        key: &IdempotencyKey,
        method: &str,
        args: TypedSchemaValue,
    ) -> anyhow::Result<T> {
        executor
            .complete_promise(&self.component.environment_id, cancel, vec![])
            .await?;
        output
            .wait_for_stdout(&format!("{} future dropped\n", self.progress), GATE_TIMEOUT)
            .await?;
        within(
            GATE_TIMEOUT,
            format!(
                "the dropped {} returns before its retained call",
                self.progress
            ),
            self.invoke(executor, Some(key), method, args),
        )
        .await?
    }

    async fn await_result<T: FromSchema + Send>(
        &self,
        executor: &TestWorkerExecutor,
        key: &IdempotencyKey,
        method: &str,
        args: TypedSchemaValue,
    ) -> anyhow::Result<T> {
        within(
            GATE_TIMEOUT,
            format!("the {} result", self.progress),
            self.invoke(executor, Some(key), method, args),
        )
        .await?
    }

    async fn read_total(&self, executor: &TestWorkerExecutor) -> anyhow::Result<u64> {
        self.invoke(executor, None, "read_total", data_value!())
            .await
    }

    /// The oplog with every entry the held call has appended so far.
    async fn admitted_history(
        &self,
        executor: &TestWorkerExecutor,
    ) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        executor.commit_oplog(&self.id.agent_id).await?;
        executor.get_oplog(&self.id, OplogIndex::INITIAL).await
    }

    /// The oplog once the agent is idle, after checking the settled-history invariants.
    async fn settled_history(
        &self,
        executor: &TestWorkerExecutor,
    ) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        executor
            .wait_for_status(&self.id, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let history = executor.get_oplog(&self.id, OplogIndex::INITIAL).await?;
        OplogShape::of(&history).assert_settled();
        Ok(history)
    }
}

/// The `Start` of a held call and the `AgentInvocationStarted` of the invocation that made it.
struct HeldStart {
    method_start: OplogIndex,
    start: PublicOplogEntryWithIndex,
}

impl HeldStart {
    /// The single `Start` of `function`, which must belong to the invocation of `method`.
    fn of(history: &[PublicOplogEntryWithIndex], method: &str, function: &str) -> Self {
        let method_start = history.method_starts(method)[0].oplog_index;
        let starts = history.starts_of(function);
        assert_eq!(starts.len(), 1, "one Start of {function}");
        assert_started_by(starts[0], method_start);
        Self {
            method_start,
            start: starts[0].clone(),
        }
    }
}

fn assert_started_by(start: &PublicOplogEntryWithIndex, method_start: OplogIndex) {
    let PublicOplogEntry::Start(entry) = &start.entry else {
        unreachable!()
    };
    assert_eq!(
        entry.invocation_id.map(|id| id.anchor),
        Some(method_start),
        "the Start at {} belongs to the invocation that made the call",
        start.oplog_index
    );
}

/// Checks that a held call completed once and that its result reached the guest exactly when
/// the guest kept its future.
fn assert_held_call_completed(call: &CallRecord<'_>, scenario: HeldCallScenario) {
    assert_eq!(call.ends.len(), 1, "the held call has one End");
    assert_eq!(
        call.deliveries.len(),
        usize::from(!scenario.drops_the_call()),
        "the result reaches a guest that kept the future"
    );
    assert_eq!(
        call.discards.len(),
        usize::from(scenario.drops_the_call()),
        "the result of a dropped future is discarded"
    );
    assert!(
        call.cancellations.is_empty(),
        "a held call completes and is not cancelled"
    );
}

const HOST_RESOLVE_AGENT_TYPE: &str = "golem::rpc::wasm-rpc::resolve-agent-type";

/// The guest method that awaits a [`HeldImport`] beside a sibling task and races it with a
/// cancellation promise. The test component names it after agent-type discovery, but its
/// `lookup` argument selects every import of [`HeldImport`].
const AWAIT_IMPORT_METHOD: &str = "discover_agent_types_with_progress";

/// An async host import that the guest awaits while the test holds it.
#[derive(Clone, Copy, Debug)]
enum HeldImport {
    AllAgentTypes,
    AgentTypeByName,
    AgentTypeOfAgent,
    /// A keyed agent lookup, held in the metadata fetch of its agent-type resolution.
    KeyedLookup,
    KeyedLookupEndReceipt,
    KeyedLookupLostEnd,
    RpcUpsert,
    /// An RPC upsert, held in the metadata fetch of its agent-type resolution.
    RpcUpsertPrelude,
    RpcUpsertLostEnd,
    RpcGetById,
    RpcBindSelf,
    RpcBindSelfLostEnd,
    ApiResolveComponentId,
    ApiSelfMetadata,
    ApiAgentMetadata,
    ApiGetAgentsNext,
    ApiGetOplogNext,
    ApiSearchOplogNext,
    ApiEnrichOplogEntries,
    DurableStreamReaderOpen,
    DurableStreamWriterOpen,
    ToolGetAllTools,
    ToolGetTool,
    ToolCreateStdin,
    ToolCreateOutput,
}

/// Where the test holds an import.
#[derive(Clone)]
enum ImportHold {
    /// Inside the cached component-metadata fetch, before the import has an `End`.
    MetadataFetch,
    /// After the `End` of the host function is enqueued, before the guest observes it.
    EndReceipt(HostFunctionName),
    /// At the `End` of the host function, whose append fails as a crash before it.
    LostEnd(HostFunctionName),
}

/// The agent-type names or IDs that a completed import returns to the guest.
#[derive(Clone, Copy)]
enum ImportResult {
    IncludesSharedTally,
    SharedTally,
    Agent,
    IncludesAgent,
    Component,
}

/// The cached component-metadata fetches of one import.
#[derive(Clone, Copy)]
enum MetadataFetches {
    None,
    /// One fetch before the held `End`; a restart while the `End` is held does not repeat it.
    One,
    /// One fetch per live attempt, because the hold is inside the fetch.
    OnePerAttempt,
    /// The agent operations read component metadata only for their live permission check, so
    /// their count is taken as observed; a completed replay must not add to it.
    AsObserved,
}

/// The hold of an import, armed before the guest reaches it.
struct ImportGate {
    entered: oneshot::Receiver<()>,
    release: oneshot::Sender<()>,
}

impl HeldImport {
    /// The `lookup` argument of [`AWAIT_IMPORT_METHOD`] that selects the import.
    fn guest_lookup(self) -> &'static str {
        match self {
            Self::AllAgentTypes => "all",
            Self::AgentTypeByName => "named",
            Self::AgentTypeOfAgent => "by-id",
            Self::KeyedLookup | Self::KeyedLookupEndReceipt | Self::KeyedLookupLostEnd => "keyed",
            Self::RpcUpsert | Self::RpcUpsertPrelude | Self::RpcUpsertLostEnd => "rpc-upsert",
            Self::RpcGetById => "rpc-get-by-id",
            Self::RpcBindSelf | Self::RpcBindSelfLostEnd => "rpc-bind-self",
            Self::ApiResolveComponentId => "api-resolve-component",
            Self::ApiSelfMetadata => "api-self-metadata",
            Self::ApiAgentMetadata => "api-agent-metadata",
            Self::ApiGetAgentsNext => "api-get-next",
            Self::ApiGetOplogNext => "api-get-oplog-next",
            Self::ApiSearchOplogNext => "api-search-oplog-next",
            Self::ApiEnrichOplogEntries => "api-enrich-oplog",
            Self::DurableStreamReaderOpen => "stream-reader-open",
            Self::DurableStreamWriterOpen => "stream-writer-open",
            Self::ToolGetAllTools => "tool-all",
            Self::ToolGetTool => "tool-get",
            Self::ToolCreateStdin => "tool-create-stdin",
            Self::ToolCreateOutput => "tool-create-output",
        }
    }

    fn hold(self) -> ImportHold {
        match self {
            Self::AllAgentTypes
            | Self::AgentTypeByName
            | Self::AgentTypeOfAgent
            | Self::KeyedLookup
            | Self::RpcUpsertPrelude => ImportHold::MetadataFetch,
            Self::KeyedLookupEndReceipt => {
                ImportHold::EndReceipt(HostFunctionName::GolemAgentLookupAgentId)
            }
            Self::KeyedLookupLostEnd => {
                ImportHold::LostEnd(HostFunctionName::GolemAgentLookupAgentId)
            }
            Self::RpcUpsert => ImportHold::EndReceipt(HostFunctionName::GolemRpcWasmRpcUpsert),
            Self::RpcUpsertLostEnd => ImportHold::LostEnd(HostFunctionName::GolemRpcWasmRpcUpsert),
            Self::RpcGetById => ImportHold::EndReceipt(HostFunctionName::GolemRpcWasmRpcGetById),
            Self::RpcBindSelf => ImportHold::EndReceipt(HostFunctionName::GolemRpcWasmRpcBindSelf),
            Self::RpcBindSelfLostEnd => {
                ImportHold::LostEnd(HostFunctionName::GolemRpcWasmRpcBindSelf)
            }
            Self::ApiResolveComponentId => {
                ImportHold::EndReceipt(HostFunctionName::GolemApiResolveComponentId)
            }
            Self::ApiSelfMetadata => {
                ImportHold::EndReceipt(HostFunctionName::GolemApiGetSelfMetadata)
            }
            Self::ApiAgentMetadata => {
                ImportHold::EndReceipt(HostFunctionName::GolemApiGetAgentMetadata)
            }
            Self::ApiGetAgentsNext => ImportHold::EndReceipt(HostFunctionName::GolemApiGetAgents),
            Self::ApiGetOplogNext => ImportHold::EndReceipt(HostFunctionName::GolemApiGetOplogNext),
            Self::ApiSearchOplogNext => {
                ImportHold::EndReceipt(HostFunctionName::GolemApiSearchOplogNext)
            }
            Self::ApiEnrichOplogEntries => {
                ImportHold::EndReceipt(HostFunctionName::GolemApiEnrichOplogEntries)
            }
            Self::DurableStreamReaderOpen => {
                ImportHold::EndReceipt(HostFunctionName::GolemAgentDurableStreamReaderOpen)
            }
            Self::DurableStreamWriterOpen => {
                ImportHold::EndReceipt(HostFunctionName::GolemAgentDurableStreamWriterOpen)
            }
            Self::ToolGetAllTools => ImportHold::EndReceipt(HostFunctionName::GolemToolGetAllTools),
            Self::ToolGetTool => ImportHold::EndReceipt(HostFunctionName::GolemToolGetTool),
            Self::ToolCreateStdin => ImportHold::EndReceipt(HostFunctionName::GolemToolCreateStdin),
            Self::ToolCreateOutput => {
                ImportHold::EndReceipt(HostFunctionName::GolemToolCreateOutput)
            }
        }
    }

    /// The host function of the `Start` that the test holds.
    fn held_function(self) -> &'static str {
        match self {
            Self::AllAgentTypes => "golem::agent::get_all_agent_types",
            Self::AgentTypeByName => "golem::agent::get_agent_type",
            Self::AgentTypeOfAgent => "golem::agent::get_agent_type_by_agent_id",
            Self::KeyedLookup | Self::RpcUpsertPrelude => HOST_RESOLVE_AGENT_TYPE,
            Self::KeyedLookupEndReceipt | Self::KeyedLookupLostEnd => {
                "golem::agent::lookup_agent_id"
            }
            Self::RpcUpsert | Self::RpcUpsertLostEnd => "golem::rpc::wasm-rpc::upsert",
            Self::RpcGetById => "golem::rpc::wasm-rpc::get-by-id",
            Self::RpcBindSelf | Self::RpcBindSelfLostEnd => "golem::rpc::wasm-rpc::bind-self",
            Self::ApiResolveComponentId => "golem::api::resolve_component_id",
            Self::ApiSelfMetadata => "golem::api::get_self_metadata",
            Self::ApiAgentMetadata => "golem::api::get_agent_metadata",
            Self::ApiGetAgentsNext => "golem::api::get-agents::get-next",
            Self::ApiGetOplogNext => "golem::api::get-oplog::get-next",
            Self::ApiSearchOplogNext => "golem::api::search-oplog::get-next",
            Self::ApiEnrichOplogEntries => "golem::api::oplog::enrich-oplog-entries",
            Self::DurableStreamReaderOpen => {
                "golem::agent::durable-streams::durable-stream-reader::open"
            }
            Self::DurableStreamWriterOpen => {
                "golem::agent::durable-streams::durable-stream-writer::open"
            }
            Self::ToolGetAllTools => "golem::tool::host::get_all_tools",
            Self::ToolGetTool => "golem::tool::host::get_tool",
            Self::ToolCreateStdin => "golem::tool::host::create-stdin",
            Self::ToolCreateOutput => "golem::tool::host::create-output",
        }
    }

    /// The host function of the effect that follows an agent-type resolution, for an import
    /// that resolves the agent type first.
    fn effect_after_resolution(self) -> Option<&'static str> {
        match self {
            Self::KeyedLookup | Self::KeyedLookupEndReceipt | Self::KeyedLookupLostEnd => {
                Some("golem::agent::lookup_agent_id")
            }
            Self::RpcUpsert | Self::RpcUpsertPrelude | Self::RpcUpsertLostEnd => {
                Some("golem::rpc::wasm-rpc::upsert")
            }
            _ => None,
        }
    }

    fn result(self) -> ImportResult {
        match self {
            Self::AllAgentTypes => ImportResult::IncludesSharedTally,
            Self::AgentTypeByName | Self::AgentTypeOfAgent => ImportResult::SharedTally,
            Self::ApiResolveComponentId => ImportResult::Component,
            Self::ApiGetAgentsNext => ImportResult::IncludesAgent,
            _ => ImportResult::Agent,
        }
    }

    fn metadata_fetches(self) -> MetadataFetches {
        match self {
            Self::AllAgentTypes
            | Self::AgentTypeByName
            | Self::AgentTypeOfAgent
            | Self::KeyedLookup
            | Self::RpcUpsertPrelude => MetadataFetches::OnePerAttempt,
            Self::KeyedLookupEndReceipt
            | Self::KeyedLookupLostEnd
            | Self::RpcUpsert
            | Self::RpcUpsertLostEnd => MetadataFetches::One,
            Self::ApiSelfMetadata
            | Self::ApiAgentMetadata
            | Self::ApiGetAgentsNext
            | Self::ApiGetOplogNext
            | Self::ApiSearchOplogNext
            | Self::ApiEnrichOplogEntries => MetadataFetches::AsObserved,
            Self::RpcGetById
            | Self::RpcBindSelf
            | Self::RpcBindSelfLostEnd
            | Self::ApiResolveComponentId
            | Self::DurableStreamReaderOpen
            | Self::DurableStreamWriterOpen
            | Self::ToolGetAllTools
            | Self::ToolGetTool
            | Self::ToolCreateStdin
            | Self::ToolCreateOutput => MetadataFetches::None,
        }
    }

    fn resolves_component_by_name(self) -> bool {
        matches!(self, Self::ApiResolveComponentId)
    }

    /// The name the test stores the component under, for the import that resolves it by name.
    fn component_name(self, context: &TestContext) -> Option<String> {
        // The test component service resolves names across every environment of the process.
        self.resolves_component_by_name()
            .then(|| format!("discovery-resolve-target-{}", context.redis_prefix()))
    }

    fn guest_argument(self, component_name: Option<&str>) -> String {
        match component_name {
            Some(name) => format!("{}:{name}", self.guest_lookup()),
            None => self.guest_lookup().to_string(),
        }
    }
}

impl ImportHold {
    fn arm(
        self,
        executor: &TestWorkerExecutor,
        outage: &ComponentServiceOutage,
        agent: &OwnedAgentId,
    ) -> ImportGate {
        let (entered, release) = match self {
            Self::MetadataFetch => {
                let gate = outage.gate_cached_metadata();
                (gate.entered, gate.release)
            }
            Self::EndReceipt(function) => {
                executor.gate_next_oplog_function_end(&agent.agent_id, function, false)
            }
            Self::LostEnd(function) => {
                executor.gate_next_oplog_function_end(&agent.agent_id, function, true)
            }
        };
        ImportGate { entered, release }
    }

    /// The `End` entries of the held call while it is held.
    fn ends_while_held(self) -> usize {
        usize::from(matches!(self, Self::EndReceipt(_)))
    }
}

impl ImportResult {
    fn assert_matches(self, result: &[String], agent: &HeldCallAgent) {
        let agent_id = agent.id.agent_id.as_uuid().to_string();
        match self {
            Self::IncludesSharedTally => assert!(result.iter().any(|name| name == "SharedTally")),
            Self::SharedTally => assert_eq!(result, &["SharedTally".to_string()]),
            Self::Agent => assert_eq!(result, &[agent_id]),
            Self::IncludesAgent => assert!(result.contains(&agent_id)),
            Self::Component => assert_eq!(result, &[agent.component.id.0.to_string()]),
        }
    }
}

impl MetadataFetches {
    fn expected(self, before: usize, observed: usize, scenario: HeldCallScenario) -> usize {
        match self {
            Self::None => before,
            Self::One => before + 1,
            Self::OnePerAttempt => before + scenario.live_attempts(),
            Self::AsObserved => observed,
        }
    }
}

/// The call whose result reaches the guest: the effect after the agent-type resolution of an
/// import that resolves one, or the held call itself.
fn delivered_call<'a>(
    history: &'a [PublicOplogEntryWithIndex],
    import: HeldImport,
    held: &HeldStart,
) -> CallRecord<'a> {
    let Some(effect) = import.effect_after_resolution() else {
        return history.call(held.start.oplog_index);
    };
    let resolutions = history.starts_of(HOST_RESOLVE_AGENT_TYPE);
    assert_eq!(resolutions.len(), 1, "the agent type is resolved once");
    let resolution = history.call(resolutions[0].oplog_index);
    assert_eq!(resolution.ends.len(), 1);
    assert!(
        resolution.deliveries.is_empty(),
        "the resolution is internal to the import and is not delivered to the guest"
    );
    assert!(resolution.discards.is_empty());
    assert!(resolution.cancellations.is_empty());
    let effects = history.starts_of(effect);
    assert_eq!(effects.len(), 1, "one Start of {effect}");
    assert_started_by(effects[0], held.method_start);
    let call = history.call(effects[0].oplog_index);
    assert_eq!(call.ends.len(), 1);
    call
}

/// A held async import yields to a sibling task and to a sibling invocation, completes once,
/// and replays from its recorded `End` without repeating its metadata reads.
async fn a_held_import_yields_to_a_sibling_and_replays(
    import: HeldImport,
    scenario: HeldCallScenario,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    guest: &PrecompiledComponent,
) -> anyhow::Result<()> {
    const SIBLING_AMOUNT: u64 = 17;
    let context = TestContext::new(last_unique_id);
    let outage = Arc::new(ComponentServiceOutage::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::default().with_component_service_outage(&outage),
    )
    .await?;
    let component_name = import.component_name(&context);
    let agent = HeldCallAgent::start(
        &executor,
        &context,
        guest,
        component_name.as_deref(),
        Addressing::ById,
        "agent-type discovery",
    )
    .await?;
    let cancel = agent.cancel_promise(&executor, scenario).await?;
    let fetches_before = outage.cached_metadata_fetches();
    let gate = import.hold().arm(&executor, &outage, &agent.id);
    let key = IdempotencyKey::fresh();
    let args = data_value!(
        cancel.clone(),
        import.guest_argument(component_name.as_deref()),
        golem_schema::AgentId::new(agent.id.agent_id.as_uuid())
    );
    let mut output = executor.make_worker_log_event_stream(&agent.id).await?;

    agent
        .schedule(&executor, &key, AWAIT_IMPORT_METHOD, args.clone())
        .await?;
    within(
        GATE_TIMEOUT,
        "the guest reaches the held import",
        gate.entered,
    )
    .await??;

    // The held import leaves the guest's sibling task and other invocations running.
    agent.wait_for_sibling_task(&mut output).await?;
    let admitted = agent.admitted_history(&executor).await?;
    let held = HeldStart::of(&admitted, AWAIT_IMPORT_METHOD, import.held_function());
    assert_eq!(
        admitted.call(held.start.oplog_index).ends.len(),
        import.hold().ends_while_held(),
        "the End receipt gate holds observation after enqueue; the metadata gate holds before End"
    );
    agent
        .assert_sibling_invocation_progresses(&executor, SIBLING_AMOUNT)
        .await?;
    if let Some(cancel) = &cancel {
        let dropped: Option<Vec<String>> = agent
            .drop_held_call(
                &executor,
                &mut output,
                cancel,
                &key,
                AWAIT_IMPORT_METHOD,
                args.clone(),
            )
            .await?;
        assert_eq!(dropped, None);
    }

    let executor = scenario.restart_if_pending(executor).await?;
    let _ = gate.release.send(());
    let result: Option<Vec<String>> = agent
        .await_result(&executor, &key, AWAIT_IMPORT_METHOD, args.clone())
        .await?;

    // The import completes once, under its original Start.
    assert_eq!(result.is_some(), !scenario.drops_the_call());
    if let Some(result) = &result {
        import.result().assert_matches(result, &agent);
    }
    let history = agent.settled_history(&executor).await?;
    assert_eq!(history.starts_of(import.held_function()), vec![&held.start]);
    assert_eq!(history.call(held.start.oplog_index).ends.len(), 1);
    assert_held_call_completed(&delivered_call(&history, import, &held), scenario);

    // The import reads component metadata only on its live attempts.
    let fetches = import.metadata_fetches().expected(
        fetches_before,
        outage.cached_metadata_fetches(),
        scenario,
    );
    assert_eq!(outage.cached_metadata_fetches(), fetches);
    let resolutions = outage.resolutions();
    assert_eq!(resolutions > 0, import.resolves_component_by_name());

    // Replay of the completed import returns its recorded result without reading metadata again.
    if scenario.replays_completed_history() {
        let executor = executor.restart(Teardown::Drop).await?;
        assert_eq!(agent.read_total(&executor).await?, SIBLING_AMOUNT);
        let replayed: Option<Vec<String>> = agent
            .invoke(&executor, Some(&key), AWAIT_IMPORT_METHOD, args)
            .await?;
        assert_eq!(replayed, result);
        assert_eq!(outage.cached_metadata_fetches(), fetches);
        assert_eq!(outage.resolutions(), resolutions);
    }
    Ok(())
}

rust_guest_test!(
    oplog_reader_dropped_batch,
    an_oplog_reader_moves_only_past_batches_the_guest_receives()
);

/// A guest that drops a `get-oplog` read while the executor persists the batch does not lose that
/// batch: the next read of the same reader returns it again. Replay moves the reader past the
/// batches that the guest received, so a read after a restart continues after them. The guest
/// drops the read before the host import returns; a guest cannot causally drop a returned read
/// before it receives the return, so this does not cover that case.
async fn an_oplog_reader_moves_only_past_batches_the_guest_receives(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    guest: &PrecompiledComponent,
) -> anyhow::Result<()> {
    const READ_BATCH: &str = "read_oplog_batch";
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let agent = HeldCallAgent::start(
        &executor,
        &context,
        guest,
        None,
        Addressing::ById,
        "oplog batch read",
    )
    .await?;
    let own_oplog = golem_schema::AgentId::new(agent.id.agent_id.as_uuid());
    agent
        .invoke::<()>(&executor, None, "open_oplog_reader", data_value!(own_oplog))
        .await?;
    let cancel = agent.create_release(&executor).await?;
    let (read_entered, release_read) = executor.gate_next_oplog_function_end(
        &agent.id.agent_id,
        HostFunctionName::GolemApiGetOplogNext,
        false,
    );
    let mut output = executor.make_worker_log_event_stream(&agent.id).await?;

    // The executor reads the first batch, and the guest drops the read before it receives it.
    let dropped_key = IdempotencyKey::fresh();
    let dropped_args = data_value!(Some(cancel.clone()));
    agent
        .schedule(&executor, &dropped_key, READ_BATCH, dropped_args.clone())
        .await?;
    within(
        GATE_TIMEOUT,
        "the executor reads the first batch",
        read_entered,
    )
    .await??;
    let dropped: Option<bool> = agent
        .drop_held_call(
            &executor,
            &mut output,
            &cancel,
            &dropped_key,
            READ_BATCH,
            dropped_args,
        )
        .await?;
    assert_eq!(dropped, None);
    let _ = release_read.send(());

    // The next read returns the dropped batch again.
    let after_drop: Option<bool> = agent
        .invoke(
            &executor,
            None,
            READ_BATCH,
            data_value!(Option::<PromiseId>::None),
        )
        .await?;
    assert_eq!(
        after_drop,
        Some(true),
        "the read after the dropped batch starts again at the agent's create entry"
    );
    let history = agent.settled_history(&executor).await?;
    let dropped_read = history.starts_of(HeldImport::ApiGetOplogNext.held_function())[0];
    let dropped_read = history.call(dropped_read.oplog_index);
    assert_eq!(
        (dropped_read.deliveries.len(), dropped_read.discards.len()),
        (0, 1),
        "the dropped batch is discarded, not delivered"
    );

    // Replay moves the reader past the batch that the guest received.
    let executor = executor.restart(Teardown::Drop).await?;
    let after_restart: Option<bool> = agent
        .invoke(
            &executor,
            None,
            READ_BATCH,
            data_value!(Option::<PromiseId>::None),
        )
        .await?;
    assert_eq!(
        after_restart,
        Some(false),
        "the read after the restart continues after the received batch"
    );
    Ok(())
}

rust_guest_test!(
    oplog_commit_live,
    a_held_oplog_commit_yields_and_completes(HeldCallScenario::Live)
);
rust_guest_test!(
    oplog_commit_pending_restart,
    a_held_oplog_commit_yields_and_completes(HeldCallScenario::PendingRestart)
);
rust_guest_test!(
    oplog_commit_dropped,
    a_held_oplog_commit_yields_and_completes(HeldCallScenario::Dropped)
);
rust_guest_test!(
    oplog_commit_interrupted,
    an_interrupt_ends_a_held_oplog_commit()
);

const OPLOG_COMMIT_METHOD: &str = "commit_oplog_with_progress";

/// An oplog commit that waits for its replicas, held after the guest's sibling task and a
/// sibling invocation progressed.
struct HeldOplogCommit {
    cancel: Option<PromiseId>,
    release: oneshot::Sender<()>,
    key: IdempotencyKey,
    args: TypedSchemaValue,
}

async fn start_oplog_commit_agent(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    guest: &PrecompiledComponent,
) -> anyhow::Result<HeldCallAgent> {
    HeldCallAgent::start(
        executor,
        context,
        guest,
        None,
        Addressing::ById,
        "oplog commit",
    )
    .await
}

/// Starts the guest's oplog commit, holds its replica wait, and checks that the guest's sibling
/// task and a sibling invocation progress meanwhile.
async fn hold_oplog_commit(
    executor: &TestWorkerExecutor,
    agent: &HeldCallAgent,
    output: &mut impl WorkerLogEventStream,
    scenario: HeldCallScenario,
) -> anyhow::Result<HeldOplogCommit> {
    let cancel = agent.cancel_promise(executor, scenario).await?;
    let (entered, release) = executor.gate_next_replica_wait(&agent.id.agent_id);
    let key = IdempotencyKey::fresh();
    let args = data_value!(cancel.clone());
    agent
        .schedule(executor, &key, OPLOG_COMMIT_METHOD, args.clone())
        .await?;
    within(
        GATE_TIMEOUT,
        "oplog commit reaches the replica wait",
        entered,
    )
    .await??;
    agent.wait_for_sibling_task(output).await?;
    agent
        .assert_sibling_invocation_progresses(executor, 17)
        .await?;
    Ok(HeldOplogCommit {
        cancel,
        release,
        key,
        args,
    })
}

/// A replica wait held by the oplog leaves the guest's sibling tasks and other invocations
/// running, and ends when the guest drops the commit.
async fn a_held_oplog_commit_yields_and_completes(
    scenario: HeldCallScenario,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    guest: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let agent = start_oplog_commit_agent(&executor, &context, guest).await?;
    let mut output = executor.make_worker_log_event_stream(&agent.id).await?;
    let HeldOplogCommit {
        cancel,
        release,
        key,
        args,
    } = hold_oplog_commit(&executor, &agent, &mut output, scenario).await?;

    if let Some(cancel) = &cancel {
        executor
            .complete_promise(&agent.component.environment_id, cancel, vec![])
            .await?;
        output
            .wait_for_stdout("oplog commit future dropped\n", GATE_TIMEOUT)
            .await?;
    }
    let executor = scenario.restart_if_pending(executor).await?;
    let _ = release.send(());
    let committed: bool = agent
        .await_result(&executor, &key, OPLOG_COMMIT_METHOD, args)
        .await?;

    assert_eq!(committed, !scenario.drops_the_call());
    agent.settled_history(&executor).await?;
    Ok(())
}

/// An interrupt completes while the oplog holds a commit in its replica wait.
async fn an_interrupt_ends_a_held_oplog_commit(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    guest: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let agent = start_oplog_commit_agent(&executor, &context, guest).await?;
    let mut output = executor.make_worker_log_event_stream(&agent.id).await?;
    let commit = hold_oplog_commit(&executor, &agent, &mut output, HeldCallScenario::Live).await?;

    within(
        CALL_TIMEOUT,
        "the interrupt to complete during the commit",
        executor.interrupt(&agent.id),
    )
    .await??;

    executor
        .wait_for_status(&agent.id, AgentStatus::Interrupted, SETTLE_TIMEOUT)
        .await?;
    drop(commit.release);
    Ok(())
}

rust_guest_test!(
    webhook_creation_live,
    a_held_webhook_creation_yields_and_replays(HeldCallScenario::Live)
);
rust_guest_test!(
    webhook_creation_pending_restart,
    a_held_webhook_creation_yields_and_replays(HeldCallScenario::PendingRestart)
);
rust_guest_test!(
    webhook_creation_completed_restart,
    a_held_webhook_creation_yields_and_replays(HeldCallScenario::CompletedRestart)
);
rust_guest_test!(
    webhook_creation_dropped,
    a_held_webhook_creation_yields_and_replays(HeldCallScenario::Dropped)
);

const CREATE_WEBHOOK_METHOD: &str = "create_webhook_with_progress";
const HOST_CREATE_WEBHOOK: &str = "golem::agent::create_webhook";

fn webhook_deployment(authority_and_path: &str) -> AgentDeploymentDetails {
    AgentDeploymentDetails {
        agent_type_name: AgentTypeName("SharedTally".to_string()),
        webhook_prefix_authority_and_path: Some(authority_and_path.into()),
    }
}

/// The promise of a webhook URL deployed under `hooks.example/held`.
fn webhook_promise(url: &str) -> anyhow::Result<PromiseId> {
    let encoded = url
        .split_once("://hooks.example/held/")
        .expect("deployed webhook prefix")
        .1;
    Ok(AgentWebhookId::from_base64_url(encoded)?.into_promise_id())
}

/// Webhook creation held in its agent-deployment lookup yields to a sibling task and a sibling
/// invocation, registers once, and replays its URL without looking up the deployment again.
async fn a_held_webhook_creation_yields_and_replays(
    scenario: HeldCallScenario,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    guest: &PrecompiledComponent,
) -> anyhow::Result<()> {
    const SIBLING_AMOUNT: u64 = 11;
    let context = TestContext::new(last_unique_id);
    let environment = Arc::new(TestEnvironmentStateService::default());
    environment.set_agent_deployment(
        context.default_environment_id,
        webhook_deployment("hooks.example/held"),
    );
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::default().with_environment_state(&environment),
    )
    .await?;
    let agent = HeldCallAgent::start(
        &executor,
        &context,
        guest,
        None,
        Addressing::ByKey,
        "webhook creation",
    )
    .await?;
    let promise = agent.create_release(&executor).await?;
    let cancel = agent.cancel_promise(&executor, scenario).await?;
    let lookups_before = environment.agent_deployment_calls();
    let gate = environment.pause_next_agent_deployment();
    let key = IdempotencyKey::fresh();
    let args = data_value!(promise.clone(), cancel.clone());
    let mut output = executor.make_worker_log_event_stream(&agent.id).await?;

    executor
        .invoke_agent_with_key(
            &agent.component,
            &agent.key,
            &key,
            CREATE_WEBHOOK_METHOD,
            args.clone(),
        )
        .await?;
    poll_until(
        GATE_TIMEOUT,
        POLL_INTERVAL,
        "webhook creation reaches deployment lookup",
        || async {
            let lookups = environment.agent_deployment_calls();
            Ok(if lookups == lookups_before + 1 {
                Ok(())
            } else {
                Err(format!("{lookups} deployment lookups"))
            })
        },
    )
    .await?;

    // The held deployment lookup leaves the guest's sibling task and other invocations running.
    agent.wait_for_sibling_task(&mut output).await?;
    let admitted = agent.admitted_history(&executor).await?;
    let held = HeldStart::of(&admitted, CREATE_WEBHOOK_METHOD, HOST_CREATE_WEBHOOK);
    assert!(admitted.call(held.start.oplog_index).ends.is_empty());
    agent
        .assert_sibling_invocation_progresses(&executor, SIBLING_AMOUNT)
        .await?;
    if let Some(cancel) = &cancel {
        let dropped: Option<String> = agent
            .drop_held_call(
                &executor,
                &mut output,
                cancel,
                &key,
                CREATE_WEBHOOK_METHOD,
                args.clone(),
            )
            .await?;
        assert_eq!(dropped, None);
        assert_eq!(environment.agent_deployment_calls(), lookups_before + 1);
    }

    let executor = scenario.restart_if_pending(executor).await?;
    gate.notify_one();
    let url: Option<String> = agent
        .await_result(&executor, &key, CREATE_WEBHOOK_METHOD, args.clone())
        .await?;

    // The webhook is registered once, under its original Start, for the guest's promise.
    assert_eq!(url.is_some(), !scenario.drops_the_call());
    if let Some(url) = &url {
        assert_eq!(webhook_promise(url)?, promise);
    }
    let history = agent.settled_history(&executor).await?;
    assert_eq!(history.starts_of(HOST_CREATE_WEBHOOK), vec![&held.start]);
    assert_held_call_completed(&history.call(held.start.oplog_index), scenario);
    let lookups = lookups_before + scenario.live_attempts();
    assert_eq!(environment.agent_deployment_calls(), lookups);

    // Replay returns the recorded URL even after the deployment prefix changed.
    let executor = if scenario.replays_completed_history() {
        environment.set_agent_deployment(
            context.default_environment_id,
            webhook_deployment("replacement.example/new"),
        );
        let executor = executor.restart(Teardown::Drop).await?;
        assert_eq!(agent.read_total(&executor).await?, SIBLING_AMOUNT);
        let replayed: Option<String> = agent
            .invoke(&executor, Some(&key), CREATE_WEBHOOK_METHOD, args)
            .await?;
        assert_eq!(replayed, url);
        assert_eq!(environment.agent_deployment_calls(), lookups);
        executor
    } else {
        executor
    };

    // The webhook's promise still delivers its payload.
    let payload = vec![0u8, 255, 23, 129];
    executor
        .complete_promise(&agent.component.environment_id, &promise, payload.clone())
        .await?;
    let delivered: Vec<u8> = agent
        .invoke(&executor, None, "promise_payload", data_value!(promise))
        .await?;
    assert_eq!(delivered, payload);
    Ok(())
}

/// Overrides that pass the executor's key-value storage through `faults`.
fn with_storage_faults(
    mut overrides: TestExecutorOverrides,
    faults: &KeyValueStorageFaults,
) -> TestExecutorOverrides {
    let faults = faults.clone();
    overrides.wrap_key_value_storage = Some(Arc::new(move |inner| {
        Arc::new(FaultInjectingKeyValueStorage::new(inner, faults.clone()))
    }));
    overrides
}

rust_guest_test!(
    promise_creation_live,
    a_held_promise_creation_yields_and_replays(HeldCallScenario::Live)
);
rust_guest_test!(
    promise_creation_pending_restart,
    a_held_promise_creation_yields_and_replays(HeldCallScenario::PendingRestart)
);
rust_guest_test!(
    promise_creation_completed_restart,
    a_held_promise_creation_yields_and_replays(HeldCallScenario::CompletedRestart)
);
rust_guest_test!(
    promise_creation_dropped,
    a_held_promise_creation_yields_and_replays(HeldCallScenario::Dropped)
);

const CREATE_PROMISE_METHOD: &str = "create_promise_with_progress";
const HOST_CREATE_PROMISE: &str = "golem::api::create_promise";

/// Promise creation held in storage yields to a sibling task and a sibling invocation, creates
/// the promise once, and replays without storing it again.
async fn a_held_promise_creation_yields_and_replays(
    scenario: HeldCallScenario,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    guest: &PrecompiledComponent,
) -> anyhow::Result<()> {
    const SIBLING_AMOUNT: u64 = 7;
    let context = TestContext::new(last_unique_id);
    let faults = KeyValueStorageFaults::default();
    let executor = start_with_overrides(
        deps,
        &context,
        with_storage_faults(TestExecutorOverrides::default(), &faults),
    )
    .await?;
    let agent = HeldCallAgent::start(
        &executor,
        &context,
        guest,
        None,
        Addressing::ByKey,
        "promise creation",
    )
    .await?;
    let cancel = agent.cancel_promise(&executor, scenario).await?;
    let fingerprint = executor.get_worker_metadata(&agent.id).await?.fingerprint;
    let creations_before = faults.entity_calls("create", "promise");
    let gate = faults.pause_next("create");
    let key = IdempotencyKey::fresh();
    let args = data_value!(cancel.clone());
    let mut output = executor.make_worker_log_event_stream(&agent.id).await?;

    executor
        .invoke_agent_with_key(
            &agent.component,
            &agent.key,
            &key,
            CREATE_PROMISE_METHOD,
            args.clone(),
        )
        .await?;
    within(
        GATE_TIMEOUT,
        "promise creation reaches storage",
        gate.entered(),
    )
    .await?;
    assert_eq!(
        faults.entity_calls("create", "promise"),
        creations_before + 1
    );

    // The held creation leaves the guest's sibling task and other invocations running.
    agent.wait_for_sibling_task(&mut output).await?;
    let admitted = agent.admitted_history(&executor).await?;
    let method_start = admitted.method_starts(CREATE_PROMISE_METHOD)[0].oplog_index;
    let creation_starts = admitted.starts_of(HOST_CREATE_PROMISE);
    let held = (*creation_starts.last().expect("promise creation Start")).clone();
    assert_started_by(&held, method_start);
    assert!(admitted.call(held.oplog_index).ends.is_empty());
    let promise = PromiseId {
        agent_id: agent.id.agent_id,
        fingerprint,
        oplog_idx: held.oplog_index,
    };
    agent
        .assert_sibling_invocation_progresses(&executor, SIBLING_AMOUNT)
        .await?;
    if let Some(cancel) = &cancel {
        let dropped: Option<PromiseId> = agent
            .drop_held_call(
                &executor,
                &mut output,
                cancel,
                &key,
                CREATE_PROMISE_METHOD,
                args.clone(),
            )
            .await?;
        assert_eq!(dropped, None);
        assert_eq!(
            faults.entity_calls("create", "promise"),
            creations_before + 1
        );
    }

    let executor = scenario.restart_if_pending(executor).await?;
    gate.release();
    let created: Option<PromiseId> = agent
        .await_result(&executor, &key, CREATE_PROMISE_METHOD, args)
        .await?;

    // The promise is created once, under its original Start.
    assert_eq!(
        created,
        (!scenario.drops_the_call()).then_some(promise.clone())
    );
    let history = agent.settled_history(&executor).await?;
    let settled_starts = history.starts_of(HOST_CREATE_PROMISE);
    assert_eq!(settled_starts.len(), creation_starts.len());
    assert_eq!(*settled_starts.last().unwrap(), &held);
    assert_held_call_completed(&history.call(held.oplog_index), scenario);
    let creations = creations_before + scenario.live_attempts();
    assert_eq!(faults.entity_calls("create", "promise"), creations);

    // Replay of the completed creation does not store the promise again.
    let executor = if scenario.replays_completed_history() {
        let executor = executor.restart(Teardown::Drop).await?;
        assert_eq!(agent.read_total(&executor).await?, SIBLING_AMOUNT);
        assert_eq!(faults.entity_calls("create", "promise"), creations);
        executor
    } else {
        executor
    };

    // The created promise delivers its payload.
    let payload = vec![0u8, 255, 19, 128, 3];
    executor
        .complete_promise(&agent.component.environment_id, &promise, payload.clone())
        .await?;
    let delivered: Vec<u8> = agent
        .invoke(&executor, None, "promise_payload", data_value!(promise))
        .await?;
    assert_eq!(delivered, payload);
    Ok(())
}

rust_guest_test!(
    promise_completion_live,
    a_held_promise_completion_yields_and_replays(HeldCallScenario::Live, PromiseOwner::Local)
);
rust_guest_test!(
    promise_completion_pending_restart,
    a_held_promise_completion_yields_and_replays(
        HeldCallScenario::PendingRestart,
        PromiseOwner::Local
    )
);
rust_guest_test!(
    promise_completion_completed_restart,
    a_held_promise_completion_yields_and_replays(
        HeldCallScenario::CompletedRestart,
        PromiseOwner::Local
    )
);
rust_guest_test!(
    promise_completion_dropped,
    a_held_promise_completion_yields_and_replays(HeldCallScenario::Dropped, PromiseOwner::Local)
);
rust_guest_test!(
    promise_completion_remote_live,
    a_held_promise_completion_yields_and_replays(HeldCallScenario::Live, PromiseOwner::Remote)
);
rust_guest_test!(
    promise_completion_remote_pending_restart,
    a_held_promise_completion_yields_and_replays(
        HeldCallScenario::PendingRestart,
        PromiseOwner::Remote
    )
);
rust_guest_test!(
    promise_completion_remote_completed_restart,
    a_held_promise_completion_yields_and_replays(
        HeldCallScenario::CompletedRestart,
        PromiseOwner::Remote
    )
);
rust_guest_test!(
    promise_completion_remote_dropped,
    a_held_promise_completion_yields_and_replays(HeldCallScenario::Dropped, PromiseOwner::Remote)
);
rust_guest_test!(
    promise_completion_local_to_remote_pending_restart,
    a_held_promise_completion_yields_and_replays(
        HeldCallScenario::PendingRestart,
        PromiseOwner::MovesToRemoteOnRestart
    )
);

const HOST_COMPLETE_PROMISE: &str = "golem::api::complete_promise";

/// The agent that owns the promise a held completion completes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PromiseOwner {
    /// The completing agent, which also waits for the promise.
    Local,
    /// Another agent, which the shard service reports on another executor, so the completion goes
    /// through the worker service.
    Remote,
    /// Another agent, which the shard service reports on another executor only once the executor
    /// restarts while the completion is held.
    MovesToRemoteOnRestart,
}

impl PromiseOwner {
    fn is_local(self) -> bool {
        self == Self::Local
    }

    fn remote_from_start(self) -> bool {
        self == Self::Remote
    }

    fn remote_after_restart(self) -> bool {
        self == Self::MovesToRemoteOnRestart
    }
}

/// The agent that owns the promise.
struct PromiseTarget {
    key: ParsedAgentKey,
    id: OwnedAgentId,
}

impl PromiseTarget {
    async fn start(
        executor: &TestWorkerExecutor,
        context: &TestContext,
        agent: &HeldCallAgent,
        owner: PromiseOwner,
    ) -> anyhow::Result<Self> {
        if owner.is_local() {
            return Ok(Self {
                key: agent.key.clone(),
                id: agent.id.clone(),
            });
        }
        let key = agent_key!("SharedTally", format!("{}-target", context.redis_prefix()));
        let id = executor
            .start_agent(&agent.component.id, key.clone())
            .await?;
        Ok(Self { key, id })
    }

    /// Starts `promise_payload` under `waiter` and waits until it awaits `promise`.
    async fn start_waiting(
        &self,
        executor: &TestWorkerExecutor,
        component: &ComponentDto,
        waiter: &IdempotencyKey,
        promise: &PromiseId,
    ) -> anyhow::Result<()> {
        executor
            .invoke_agent_with_key(
                component,
                &self.key,
                waiter,
                "promise_payload",
                data_value!(promise.clone()),
            )
            .await?;
        poll_until(
            GATE_TIMEOUT,
            POLL_INTERVAL,
            "active promise waiter",
            || async {
                executor.commit_oplog(&self.id.agent_id).await?;
                let history = executor.get_oplog(&self.id, OplogIndex::INITIAL).await?;
                Ok((!history
                    .starts_of("golem::api::get_promise_result")
                    .is_empty())
                .then_some(())
                .ok_or_else(|| "promise waiter has not started".to_string()))
            },
        )
        .await
    }

    async fn payload(
        &self,
        executor: &TestWorkerExecutor,
        component: &ComponentDto,
        promise: &PromiseId,
    ) -> anyhow::Result<Vec<u8>> {
        executor
            .invoke_and_await_typed(
                component,
                &self.key,
                "promise_payload",
                data_value!(promise.clone()),
            )
            .await
    }
}

/// The guest call that completes the promise: one that completes it beside a sibling task, or
/// one that races the completion with a cancellation promise and drops it.
struct CompletionCall {
    method: &'static str,
    args: TypedSchemaValue,
    has_sibling_task: bool,
}

impl CompletionCall {
    fn new(
        scenario: HeldCallScenario,
        promise: &PromiseId,
        payload: &[u8],
        cancel: &PromiseId,
    ) -> Self {
        if scenario.drops_the_call() {
            Self {
                method: "drop_pending_promise_completion",
                args: data_value!(promise.clone(), payload.to_vec(), cancel.clone()),
                has_sibling_task: false,
            }
        } else {
            Self {
                method: "complete_promise_payload",
                args: data_value!(promise.clone(), payload.to_vec()),
                has_sibling_task: true,
            }
        }
    }
}

/// Checks the request the worker service received to complete `promise` on its remote owner.
fn assert_remote_completion(
    request: &CompletePromiseRequest,
    promise: &PromiseId,
    payload: &[u8],
    context: &TestContext,
    component: &ComponentDto,
) -> anyhow::Result<()> {
    assert_eq!(request.agent_id, Some(promise.agent_id.into()));
    assert_eq!(
        request.environment_id,
        Some(component.environment_id.into())
    );
    let parameters = request.complete_parameters.as_ref().unwrap();
    assert_eq!(parameters.oplog_idx, promise.oplog_idx.as_u64());
    assert_eq!(parameters.fingerprint, Some(promise.fingerprint.0.into()));
    assert_eq!(parameters.data, payload);
    let auth = AuthCtx::try_from(request.auth_ctx.clone().unwrap()).map_err(anyhow::Error::msg)?;
    let AuthCtx::Agent(auth) = auth else {
        anyhow::bail!("remote completion did not capture agent authority")
    };
    assert_eq!(auth.account_id, context.account_id);
    Ok(())
}

/// Promise completion held in storage yields to a sibling task and a sibling invocation,
/// completes the promise once, locally or through the worker service, and replays without
/// completing it again.
async fn a_held_promise_completion_yields_and_replays(
    scenario: HeldCallScenario,
    owner: PromiseOwner,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    guest: &PrecompiledComponent,
) -> anyhow::Result<()> {
    const SIBLING_AMOUNT: u64 = 7;
    let context = TestContext::new(last_unique_id);
    let faults = KeyValueStorageFaults::default();
    let service = EmulatedWorkerService::start(Default::default()).await?;
    let (overrides, ownership) = fake_ownership();
    let executor = start_with_overrides(
        deps,
        &context,
        with_storage_faults(overrides, &faults).with_worker_service(&service),
    )
    .await?;
    let agent = HeldCallAgent::start(
        &executor,
        &context,
        guest,
        None,
        Addressing::ByKey,
        "promise completion",
    )
    .await?;
    let target = PromiseTarget::start(&executor, &context, &agent, owner).await?;
    let promise: PromiseId = executor
        .invoke_and_await_typed(
            &agent.component,
            &target.key,
            "create_release",
            data_value!(),
        )
        .await?;
    let cancel = agent.create_release(&executor).await?;
    // Hydrate the cancellation signal before arming the completion gate: its first poll
    // uses the same storage label as completion's existence check.
    let _cancel_handle = if scenario.drops_the_call() {
        Some(
            executor
                .active_agent(&agent.id)
                .await
                .expect("started agent must be resident")
                .primary()
                .all()
                .promise_service()
                .poll(agent.component.environment_id, cancel.clone())
                .await?,
        )
    } else {
        None
    };
    let waiter = IdempotencyKey::fresh();
    if owner.is_local() {
        target
            .start_waiting(&executor, &agent.component, &waiter, &promise)
            .await?;
    }
    let payload = vec![0u8, 255, 19, 128, 3];
    let call = CompletionCall::new(scenario, &promise, &payload, &cancel);
    let completions_before = faults.entity_calls("complete", "promise");
    let gate = faults.pause_next("complete");
    let key = IdempotencyKey::fresh();
    let mut output = executor.make_worker_log_event_stream(&agent.id).await?;
    if owner.remote_from_start() {
        ownership.report_remote_once(promise.agent_id);
    }

    executor
        .invoke_agent_with_key(
            &agent.component,
            &agent.key,
            &key,
            call.method,
            call.args.clone(),
        )
        .await?;
    within(
        GATE_TIMEOUT,
        "promise completion reaches storage",
        gate.entered(),
    )
    .await?;
    assert_eq!(
        faults.entity_calls("complete", "promise"),
        completions_before
    );

    // The held completion leaves the guest's sibling task and other invocations running.
    let admitted = agent.admitted_history(&executor).await?;
    let held = HeldStart::of(&admitted, call.method, HOST_COMPLETE_PROMISE);
    assert!(admitted.call(held.start.oplog_index).ends.is_empty());
    if call.has_sibling_task {
        agent.wait_for_sibling_task(&mut output).await?;
    }
    let requests = service.promise_completions();
    assert_eq!(requests.len(), usize::from(owner.remote_from_start()));
    if let Some(request) = requests.first() {
        assert_remote_completion(request, &promise, &payload, &context, &agent.component)?;
    }
    agent
        .assert_sibling_invocation_progresses(&executor, SIBLING_AMOUNT)
        .await?;
    if scenario.drops_the_call() {
        let completed: bool = agent
            .drop_held_call(
                &executor,
                &mut output,
                &cancel,
                &key,
                call.method,
                call.args.clone(),
            )
            .await?;
        assert!(!completed);
        assert_eq!(
            faults.entity_calls("complete", "promise"),
            completions_before + 1
        );
    }

    if scenario.restarts_while_pending() && owner.remote_after_restart() {
        ownership.report_remote_once(promise.agent_id);
    }
    let executor = scenario.restart_if_pending(executor).await?;
    gate.release();
    let completed: bool = agent
        .await_result(&executor, &key, call.method, call.args.clone())
        .await?;

    // The promise is completed once, under the original Start, and its waiter receives it.
    assert_eq!(completed, !scenario.drops_the_call());
    if owner.is_local() {
        let delivered: Vec<u8> = executor
            .invoke_and_await_typed_with_key(
                &agent.component,
                &target.key,
                &waiter,
                "promise_payload",
                data_value!(promise.clone()),
            )
            .await?;
        assert_eq!(delivered, payload);
    }
    let history = agent.settled_history(&executor).await?;
    assert_eq!(history.starts_of(HOST_COMPLETE_PROMISE), vec![&held.start]);
    assert_held_call_completed(&history.call(held.start.oplog_index), scenario);
    let storage_completions = completions_before + 1 + usize::from(scenario.drops_the_call());
    assert_eq!(
        faults.entity_calls("complete", "promise"),
        storage_completions
    );
    assert_eq!(
        service.promise_completions().len(),
        usize::from(owner.remote_from_start()) + usize::from(owner.remote_after_restart())
    );

    // Replay of the completed call neither completes the promise again nor asks for its owner.
    if scenario.replays_completed_history() {
        let moved_reports = ownership.agent_moved_reports();
        if owner.remote_from_start() {
            ownership.report_remote_once(promise.agent_id);
        }
        let executor = executor.restart(Teardown::Drop).await?;
        assert_eq!(agent.read_total(&executor).await?, SIBLING_AMOUNT);
        let replayed: bool = agent
            .invoke(&executor, Some(&key), call.method, call.args)
            .await?;
        assert_eq!(replayed, !scenario.drops_the_call());
        assert_eq!(
            faults.entity_calls("complete", "promise"),
            storage_completions
        );
        assert_eq!(
            service.promise_completions().len(),
            usize::from(owner.remote_from_start())
        );
        assert_eq!(ownership.agent_moved_reports(), moved_reports);
        assert_eq!(
            target
                .payload(&executor, &agent.component, &promise)
                .await?,
            payload
        );

        // A second completion of the completed promise is refused and keeps the first payload.
        let completed_again: bool = agent
            .invoke(
                &executor,
                None,
                "complete_promise_payload",
                data_value!(promise.clone(), vec![91u8, 4]),
            )
            .await?;
        assert!(!completed_again);
        assert_eq!(
            target
                .payload(&executor, &agent.component, &promise)
                .await?,
            payload
        );
        let history = agent.settled_history(&executor).await?;
        let completion_starts = history.starts_of(HOST_COMPLETE_PROMISE);
        assert_eq!(completion_starts.len(), 2);
        assert_held_call_completed(&history.call(completion_starts[0].oplog_index), scenario);
    }
    Ok(())
}

#[derive(Debug)]
struct GatedBlobProvider {
    entered: Notify,
    release: Semaphore,
    calls: AtomicUsize,
    provider_dropped: CancellationToken,
    fail_first: bool,
    operation: &'static str,
    enabled: AtomicBool,
}

#[async_trait]
impl BlobStorageDecorator for GatedBlobProvider {
    async fn create_dir_at(
        &self,
        inner: &WrappedBlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<()> {
        if op_label == self.operation
            && op_label != "clear"
            && self.enabled.load(Ordering::SeqCst)
            && matches!(&namespace, BlobStorageNamespace::CustomStorage { .. })
        {
            let _provider_lifetime = self.provider_dropped.clone().drop_guard();
            let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered.notify_one();
            self.release.acquire().await?.forget();
            if self.fail_first && attempt == 0 {
                anyhow::bail!("transient blobstore create failure");
            }
        }
        inner
            .create_dir_at(target_label, op_label, namespace, path)
            .await
    }

    async fn get_raw_slice_at(
        &self,
        inner: &WrappedBlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        start: u64,
        end: u64,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        if op_label == self.operation
            && self.enabled.load(Ordering::SeqCst)
            && matches!(&namespace, BlobStorageNamespace::CustomStorage { .. })
        {
            let _provider_lifetime = self.provider_dropped.clone().drop_guard();
            let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered.notify_one();
            self.release.acquire().await?.forget();
            if self.fail_first && attempt == 0 {
                anyhow::bail!("transient blobstore read failure");
            }
        }
        inner
            .get_raw_slice_at(target_label, op_label, namespace, path, start, end)
            .await
    }

    async fn list_dir_at(
        &self,
        inner: &WrappedBlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<Vec<PathBuf>> {
        if op_label == self.operation
            && op_label != "clear"
            && self.enabled.load(Ordering::SeqCst)
            && matches!(&namespace, BlobStorageNamespace::CustomStorage { .. })
        {
            let _provider_lifetime = self.provider_dropped.clone().drop_guard();
            let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered.notify_one();
            self.release.acquire().await?.forget();
            if self.fail_first && attempt == 0 {
                anyhow::bail!("transient blobstore read failure");
            }
        }
        inner
            .list_dir_at(target_label, op_label, namespace, path)
            .await
    }

    async fn exists_at(
        &self,
        inner: &WrappedBlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<ExistsResult> {
        if op_label == self.operation
            && self.enabled.load(Ordering::SeqCst)
            && matches!(&namespace, BlobStorageNamespace::CustomStorage { .. })
        {
            let _provider_lifetime = self.provider_dropped.clone().drop_guard();
            let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered.notify_one();
            self.release.acquire().await?.forget();
            if self.fail_first && attempt == 0 {
                anyhow::bail!("transient blobstore read failure");
            }
        }
        inner
            .exists_at(target_label, op_label, namespace, path)
            .await
    }

    async fn get_metadata_at(
        &self,
        inner: &WrappedBlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<Option<BlobMetadata>> {
        if self.operation == "move_object_after_effect"
            && op_label == "move_object"
            && self.enabled.load(Ordering::SeqCst)
            && matches!(&namespace, BlobStorageNamespace::CustomStorage { .. })
        {
            self.calls.fetch_add(1, Ordering::SeqCst);
        }
        if op_label == self.operation
            && op_label != "clear"
            && self.enabled.load(Ordering::SeqCst)
            && matches!(&namespace, BlobStorageNamespace::CustomStorage { .. })
            && !(op_label == "copy_object" && path.ends_with("second-object"))
            && !(op_label == "delete_objects" && !path.ends_with("present-object"))
            && !(op_label == "write_data" && !path.ends_with("written-object"))
        {
            let _provider_lifetime = self.provider_dropped.clone().drop_guard();
            let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered.notify_one();
            self.release.acquire().await?.forget();
            if self.fail_first && attempt == 0 {
                anyhow::bail!("transient blobstore read failure");
            }
        }
        inner
            .get_metadata_at(target_label, op_label, namespace, path)
            .await
    }

    async fn delete_at(
        &self,
        inner: &WrappedBlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<()> {
        let result = inner
            .delete_at(target_label, op_label, namespace.clone(), path)
            .await;
        if self.operation == "move_object_after_effect"
            && op_label == "move_object"
            && self.enabled.load(Ordering::SeqCst)
            && matches!(&namespace, BlobStorageNamespace::CustomStorage { .. })
            && result.is_ok()
        {
            self.entered.notify_one();
            self.release.acquire().await?.forget();
        }
        result
    }
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_pending_keyvalue_delete_yields_to_a_sibling_and_replays_without_deleting(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (present, fail_first) in [(true, false), (false, false), (true, true)] {
        let faults = KeyValueStorageFaults::default();
        let wrapped = faults.clone();
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_key_value_storage: Some(Arc::new(move |inner| {
                    Arc::new(FaultInjectingKeyValueStorage::new(inner, wrapped.clone()))
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        for key in if present {
            vec!["target", "untouched"]
        } else {
            vec!["untouched"]
        } {
            executor
                .invoke_and_await_typed::<()>(
                    &component,
                    &agent,
                    "kv_prepare",
                    data_value!(
                        "delete-store".to_string(),
                        key.to_string(),
                        vec![7u8, 0, 255, 19]
                    ),
                )
                .await?;
        }
        let before = faults.calls("delete");
        let gate = if fail_first {
            faults.gate_next(
                "delete",
                KeyValueStorageError::other("transient delete failure"),
            )
        } else {
            faults.gate_next_pass("delete")
        };
        let key = IdempotencyKey::fresh();
        let args = data_value!("delete-store".to_string(), "target".to_string());
        executor
            .invoke_agent_with_key(&component, &agent, &key, "kv_delete", args.clone())
            .await?;
        within(
            GATE_TIMEOUT,
            "keyvalue delete provider entry",
            gate.entered(),
        )
        .await?;
        let sibling = within(
            GATE_TIMEOUT,
            "sibling progress while keyvalue delete is held",
            executor.invoke_and_await_typed::<u64>(
                &component,
                &agent,
                "add_when_released",
                data_value!(Option::<PromiseId>::None, 7u64),
            ),
        )
        .await;
        gate.release();
        assert_eq!(sibling??, 7);
        let deleted: Result<(), String> = executor
            .invoke_and_await_typed_with_key(&component, &agent, &key, "kv_delete", args.clone())
            .await?;
        assert_eq!(deleted, Ok(()));
        let attempts = before + if fail_first { 2 } else { 1 };
        assert_eq!(faults.calls("delete"), attempts);
        let executor = executor.restart(Teardown::Drop).await?;
        assert_eq!(
            executor
                .invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!(),)
                .await?,
            7
        );
        let deleted: Result<(), String> = executor
            .invoke_and_await_typed_with_key(&component, &agent, &key, "kv_delete", args)
            .await?;
        assert_eq!(deleted, Ok(()));
        for (key, expected) in [("target", None), ("untouched", Some(vec![7u8, 0, 255, 19]))] {
            let stored: Result<Option<Vec<u8>>, String> = executor
                .invoke_and_await_typed(
                    &component,
                    &agent,
                    "kv_get",
                    data_value!("delete-store".to_string(), key.to_string()),
                )
                .await?;
            assert_eq!(stored, Ok(expected));
        }
        assert_eq!(
            faults.calls("delete"),
            attempts,
            "completed replay must not delete again"
        );
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let starts = history.starts_of("keyvalue::eventual::delete");
        assert_eq!(starts.len(), 1);
        let invocations = history.method_starts("kv_delete");
        assert_eq!(invocations.len(), 1);
        let PublicOplogEntry::Start(start) = &starts[0].entry else {
            unreachable!()
        };
        assert_eq!(
            start.invocation_id.expect("delete attribution").anchor,
            invocations[0].oplog_index
        );
        let call = history.call(starts[0].oplog_index);
        assert_eq!(call.ends.len(), 1);
        assert_eq!(call.deliveries.len(), 1);
        assert!(call.cancellations.is_empty());
        OplogShape::of(&history).assert_settled();
    }
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_pending_keyvalue_set_yields_to_a_sibling_and_replays_exact_bytes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for fail_first in [false, true] {
        let faults = KeyValueStorageFaults::default();
        let wrapped = faults.clone();
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_key_value_storage: Some(Arc::new(move |inner| {
                    Arc::new(FaultInjectingKeyValueStorage::new(inner, wrapped.clone()))
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        let before = faults.entity_calls("set", "custom");
        let gate = if fail_first {
            faults.gate_next("set", KeyValueStorageError::other("transient set failure"))
        } else {
            faults.gate_next_pass("set")
        };
        let key = IdempotencyKey::fresh();
        let bytes = vec![0u8, 255, 17, 3, 128];
        let args = data_value!(
            "write-store".to_string(),
            "write-key".to_string(),
            bytes.clone()
        );
        executor
            .invoke_agent_with_key(&component, &agent, &key, "kv_prepare", args.clone())
            .await?;
        within(GATE_TIMEOUT, "keyvalue set provider entry", gate.entered()).await?;
        let sibling = within(
            GATE_TIMEOUT,
            "sibling progress while keyvalue set is held",
            executor.invoke_and_await_typed::<u64>(
                &component,
                &agent,
                "add_when_released",
                data_value!(Option::<PromiseId>::None, 7u64),
            ),
        )
        .await;
        gate.release();
        assert_eq!(sibling??, 7);
        executor
            .invoke_and_await_typed_with_key::<()>(
                &component,
                &agent,
                &key,
                "kv_prepare",
                args.clone(),
            )
            .await?;
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let attempts = before + if fail_first { 2 } else { 1 };
        assert_eq!(faults.entity_calls("set", "custom"), attempts);
        let executor = executor.restart(Teardown::Drop).await?;
        assert_eq!(
            executor
                .invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!(),)
                .await?,
            7
        );
        executor
            .invoke_and_await_typed_with_key::<()>(&component, &agent, &key, "kv_prepare", args)
            .await?;
        let stored: Result<Option<Vec<u8>>, String> = executor
            .invoke_and_await_typed(
                &component,
                &agent,
                "kv_get",
                data_value!("write-store".to_string(), "write-key".to_string()),
            )
            .await?;
        assert_eq!(stored, Ok(Some(bytes)));
        assert_eq!(
            faults.entity_calls("set", "custom"),
            attempts,
            "completed replay must not write again"
        );
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let starts = history.starts_of("keyvalue::eventual::set");
        assert_eq!(starts.len(), 1);
        let invocations = history.method_starts("kv_prepare");
        assert_eq!(invocations.len(), 1);
        let PublicOplogEntry::Start(start) = &starts[0].entry else {
            unreachable!()
        };
        assert_eq!(
            start.invocation_id.expect("set attribution").anchor,
            invocations[0].oplog_index
        );
        let call = history.call(starts[0].oplog_index);
        assert_eq!(call.ends.len(), 1);
        assert_eq!(call.deliveries.len(), 1);
        assert!(call.cancellations.is_empty());
        OplogShape::of(&history).assert_settled();
    }
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_pending_keyvalue_delete_many_yields_and_replays_without_redeleting(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (empty, fail_first) in [(false, false), (true, false), (false, true)] {
        let faults = KeyValueStorageFaults::default();
        let wrapped = faults.clone();
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_key_value_storage: Some(Arc::new(move |inner| {
                    Arc::new(FaultInjectingKeyValueStorage::new(inner, wrapped.clone()))
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        for (name, bytes) in [
            ("beta", vec![0u8, 255, 17]),
            ("a", vec![3u8, 128]),
            ("untouched", vec![91u8, 4]),
        ] {
            executor
                .invoke_and_await_typed::<()>(
                    &component,
                    &agent,
                    "kv_prepare",
                    data_value!("batch-delete-store".to_string(), name.to_string(), bytes),
                )
                .await?;
        }
        let keys = if empty {
            vec![]
        } else {
            vec!["missing", "beta", "beta", "a"]
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        let gate = if fail_first {
            faults.gate_next(
                "delete_many",
                KeyValueStorageError::other("transient batch deletion"),
            )
        } else {
            faults.gate_next_pass("delete_many")
        };
        let key = IdempotencyKey::fresh();
        let args = data_value!("batch-delete-store".to_string(), keys.clone());
        executor
            .invoke_agent_with_key(&component, &agent, &key, "kv_delete_many", args.clone())
            .await?;
        within(GATE_TIMEOUT, "batch delete provider entry", gate.entered()).await?;
        let sibling = within(
            GATE_TIMEOUT,
            "sibling progress while batch deletion is held",
            executor.invoke_and_await_typed::<u64>(
                &component,
                &agent,
                "add_when_released",
                data_value!(Option::<PromiseId>::None, 7u64),
            ),
        )
        .await;
        gate.release();
        assert_eq!(sibling??, 7);
        let deleted: Result<(), String> = executor
            .invoke_and_await_typed_with_key(
                &component,
                &agent,
                &key,
                "kv_delete_many",
                args.clone(),
            )
            .await?;
        assert_eq!(deleted, Ok(()));
        for (name, expected) in [
            ("missing", None),
            ("beta", empty.then_some(vec![0u8, 255, 17])),
            ("a", empty.then_some(vec![3u8, 128])),
            ("untouched", Some(vec![91u8, 4])),
        ] {
            let stored: Result<Option<Vec<u8>>, String> = executor
                .invoke_and_await_typed(
                    &component,
                    &agent,
                    "kv_get",
                    data_value!("batch-delete-store".to_string(), name.to_string()),
                )
                .await?;
            assert_eq!(
                stored,
                Ok(expected),
                "check live deletion before reconstruction"
            );
        }
        let attempts = if fail_first { 2 } else { 1 };
        assert_eq!(faults.calls("delete_many"), attempts);
        let executor = executor.restart(Teardown::Drop).await?;
        assert_eq!(
            executor
                .invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!())
                .await?,
            7
        );
        let replayed: Result<(), String> = executor
            .invoke_and_await_typed_with_key(&component, &agent, &key, "kv_delete_many", args)
            .await?;
        assert_eq!(replayed, Ok(()));
        assert_eq!(faults.calls("delete_many"), attempts);
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let starts = history.starts_of("keyvalue::eventual_batch::delete_many");
        assert_eq!(starts.len(), 1);
        let PublicOplogEntry::Start(start) = &starts[0].entry else {
            unreachable!()
        };
        let request = HostRequestKVBucketAndKeys::from_value(
            start
                .request
                .as_ref()
                .expect("batch delete request")
                .value(),
        )?;
        assert_eq!(request.bucket, "batch-delete-store");
        assert_eq!(request.keys, keys);
        assert_eq!(
            start
                .invocation_id
                .expect("batch delete attribution")
                .anchor,
            history.method_starts("kv_delete_many")[0].oplog_index
        );
        let call = history.call(starts[0].oplog_index);
        assert_eq!(call.ends.len(), 1);
        assert_eq!(call.deliveries.len(), 1);
        assert!(call.cancellations.is_empty());
        OplogShape::of(&history).assert_settled();
    }
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_pending_keyvalue_set_many_yields_and_replays_without_rewriting(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (empty, fail_first) in [(false, false), (true, false), (false, true)] {
        let faults = KeyValueStorageFaults::default();
        let wrapped = faults.clone();
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_key_value_storage: Some(Arc::new(move |inner| {
                    Arc::new(FaultInjectingKeyValueStorage::new(inner, wrapped.clone()))
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        let values = if empty {
            vec![]
        } else {
            vec![
                ("beta".to_string(), vec![0u8, 255, 17]),
                ("a".to_string(), vec![3u8, 128]),
                ("empty".to_string(), vec![]),
            ]
        };
        executor
            .invoke_and_await_typed::<()>(
                &component,
                &agent,
                "kv_prepare",
                data_value!(
                    "batch-write-store".to_string(),
                    "untouched".to_string(),
                    vec![91u8, 4]
                ),
            )
            .await?;
        let gate = if fail_first {
            faults.gate_next(
                "set_many",
                KeyValueStorageError::other("transient batch write"),
            )
        } else {
            faults.gate_next_pass("set_many")
        };
        let key = IdempotencyKey::fresh();
        let args = data_value!("batch-write-store".to_string(), values.clone());
        executor
            .invoke_agent_with_key(&component, &agent, &key, "kv_set_many", args.clone())
            .await?;
        within(GATE_TIMEOUT, "batch write provider entry", gate.entered()).await?;
        let sibling = within(
            GATE_TIMEOUT,
            "sibling progress while batch write is held",
            executor.invoke_and_await_typed::<u64>(
                &component,
                &agent,
                "add_when_released",
                data_value!(Option::<PromiseId>::None, 7u64),
            ),
        )
        .await;
        gate.release();
        assert_eq!(sibling??, 7);
        let written: Result<(), String> = executor
            .invoke_and_await_typed_with_key(&component, &agent, &key, "kv_set_many", args.clone())
            .await?;
        assert_eq!(written, Ok(()));
        for (name, bytes) in values
            .iter()
            .chain(std::iter::once(&("untouched".to_string(), vec![91u8, 4])))
        {
            let stored: Result<Option<Vec<u8>>, String> = executor
                .invoke_and_await_typed(
                    &component,
                    &agent,
                    "kv_get",
                    data_value!("batch-write-store".to_string(), name.clone()),
                )
                .await?;
            assert_eq!(
                stored,
                Ok(Some(bytes.clone())),
                "check live batch write before reconstruction"
            );
        }
        let attempts = if fail_first { 2 } else { 1 };
        assert_eq!(faults.entity_calls("set_many", "custom"), attempts);
        let executor = executor.restart(Teardown::Drop).await?;
        assert_eq!(
            executor
                .invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!())
                .await?,
            7
        );
        let replayed: Result<(), String> = executor
            .invoke_and_await_typed_with_key(&component, &agent, &key, "kv_set_many", args)
            .await?;
        assert_eq!(replayed, Ok(()));
        assert_eq!(faults.entity_calls("set_many", "custom"), attempts);
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let starts = history.starts_of("keyvalue::eventual_batch::set_many");
        assert_eq!(starts.len(), 1);
        let PublicOplogEntry::Start(start) = &starts[0].entry else {
            unreachable!()
        };
        let request = HostRequestKVBucketAndKeySizePairs::from_value(
            start.request.as_ref().expect("batch write request").value(),
        )?;
        assert_eq!(request.bucket, "batch-write-store");
        assert_eq!(
            request.keys,
            values
                .iter()
                .map(|(key, bytes)| (key.clone(), bytes.len()))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            start.invocation_id.expect("batch write attribution").anchor,
            history.method_starts("kv_set_many")[0].oplog_index
        );
        let call = history.call(starts[0].oplog_index);
        assert_eq!(call.ends.len(), 1);
        assert_eq!(call.deliveries.len(), 1);
        assert!(call.cancellations.is_empty());
        OplogShape::of(&history).assert_settled();
    }
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_pending_keyvalue_keys_yields_and_replays_its_recorded_vector(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (empty, fail_first) in [(false, false), (true, false), (false, true)] {
        let faults = KeyValueStorageFaults::default();
        let wrapped = faults.clone();
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_key_value_storage: Some(Arc::new(move |inner| {
                    Arc::new(FaultInjectingKeyValueStorage::new(inner, wrapped.clone()))
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        let expected = if empty {
            vec![]
        } else {
            vec!["beta".to_string(), "a".to_string(), "zzz".to_string()]
        };
        for name in &expected {
            executor
                .invoke_and_await_typed::<()>(
                    &component,
                    &agent,
                    "kv_prepare",
                    data_value!("keys-store".to_string(), name.clone(), vec![17u8, 3]),
                )
                .await?;
        }
        let before = faults.calls("get_keys");
        let gate = if fail_first {
            faults.gate_next(
                "get_keys",
                KeyValueStorageError::other("transient key listing"),
            )
        } else {
            faults.gate_next_pass("get_keys")
        };
        let key = IdempotencyKey::fresh();
        let args = data_value!("keys-store".to_string());
        executor
            .invoke_agent_with_key(&component, &agent, &key, "kv_get_keys", args.clone())
            .await?;
        within(GATE_TIMEOUT, "key listing provider entry", gate.entered()).await?;
        let sibling = within(
            GATE_TIMEOUT,
            "sibling progress while key listing is held",
            executor.invoke_and_await_typed::<u64>(
                &component,
                &agent,
                "add_when_released",
                data_value!(Option::<PromiseId>::None, 7u64),
            ),
        )
        .await;
        gate.release();
        assert_eq!(sibling??, 7);
        let live: Result<Vec<String>, String> = executor
            .invoke_and_await_typed_with_key(&component, &agent, &key, "kv_get_keys", args.clone())
            .await?;
        let live = live.map_err(anyhow::Error::msg)?;
        let mut membership = live.clone();
        membership.sort();
        let mut expected = expected;
        expected.sort();
        assert_eq!(membership, expected);
        let attempts = before + if fail_first { 2 } else { 1 };
        assert_eq!(faults.calls("get_keys"), attempts);
        let executor = executor.restart(Teardown::Drop).await?;
        assert_eq!(
            executor
                .invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!())
                .await?,
            7
        );
        let replayed: Result<Vec<String>, String> = executor
            .invoke_and_await_typed_with_key(&component, &agent, &key, "kv_get_keys", args)
            .await?;
        assert_eq!(replayed, Ok(live));
        assert_eq!(
            faults.calls("get_keys"),
            attempts,
            "completed replay must not list keys again"
        );
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let starts = history.starts_of("keyvalue::eventual_batch::get_keys");
        assert_eq!(starts.len(), 1);
        let PublicOplogEntry::Start(start) = &starts[0].entry else {
            unreachable!()
        };
        let request =
            HostRequestKVBucket::from_value(start.request.as_ref().expect("keys request").value())?;
        assert_eq!(request.bucket, "keys-store");
        assert_eq!(
            start.invocation_id.expect("key listing attribution").anchor,
            history.method_starts("kv_get_keys")[0].oplog_index
        );
        let call = history.call(starts[0].oplog_index);
        assert_eq!(call.ends.len(), 1);
        assert_eq!(call.deliveries.len(), 1);
        assert!(call.cancellations.is_empty());
        OplogShape::of(&history).assert_settled();
    }
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_pending_cache_get_admission_yields_and_replays_exact_values(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for expected in [Some(vec![0u8, 255, 17, 128, 3]), Some(vec![]), None] {
        let faults = KeyValueStorageFaults::default();
        let wrapped = faults.clone();
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_key_value_storage: Some(Arc::new(move |inner| {
                    Arc::new(FaultInjectingKeyValueStorage::new(inner, wrapped.clone()))
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        if let Some(bytes) = &expected {
            executor
                .invoke_and_await_typed::<()>(
                    &component,
                    &agent,
                    "kv_prepare",
                    data_value!(
                        "__golem_wasi_keyvalue_cache".to_string(),
                        "admission-key".to_string(),
                        bytes.clone()
                    ),
                )
                .await?;
        }
        let before = faults.entity_calls("get", "custom");
        let release: PromiseId = executor
            .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
            .await?;
        let sibling_key = IdempotencyKey::fresh();
        let sibling_args = data_value!(release.clone());
        let mut output = executor.make_worker_log_event_stream(&worker).await?;
        let (promise_entered, promise_release) = executor.gate_next_oplog_function_end(
            &worker.agent_id,
            HostFunctionName::GolemApiGetPromiseResult,
            false,
        );
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                &sibling_key,
                "cache_sibling",
                sibling_args.clone(),
            )
            .await?;
        executor
            .complete_promise(&component.environment_id, &release, vec![])
            .await?;
        within(GATE_TIMEOUT, "sibling promise End receipt", promise_entered).await??;
        let mut admission = executor
            .gate_after_next_append(&worker.agent_id, |entry| {
                matches!(
                    entry,
                    OplogEntry::Start {
                        function_name: HostFunctionName::P3KeyvalueCacheGet,
                        ..
                    }
                )
            })
            .await;
        let key = IdempotencyKey::fresh();
        let args = data_value!("admission-key".to_string());
        executor
            .invoke_agent_with_key(&component, &agent, &key, "cache_get", args.clone())
            .await?;
        within(
            GATE_TIMEOUT,
            "cache get admission Start",
            admission.entered(),
        )
        .await?;
        assert_eq!(faults.entity_calls("get", "custom"), before);
        let _ = promise_release.send(());
        let progress = output
            .wait_for_stdout("cache sibling added seven\n", GATE_TIMEOUT)
            .await;
        assert_eq!(faults.entity_calls("get", "custom"), before);
        drop(admission);
        progress?;
        assert_eq!(
            executor
                .invoke_and_await_typed_with_key::<u64>(
                    &component,
                    &agent,
                    &sibling_key,
                    "cache_sibling",
                    sibling_args,
                )
                .await?,
            7
        );
        let result: Result<Option<Vec<u8>>, String> = executor
            .invoke_and_await_typed_with_key(&component, &agent, &key, "cache_get", args.clone())
            .await?;
        assert_eq!(result, Ok(expected.clone()));
        assert_eq!(faults.entity_calls("get", "custom"), before + 1);
        let executor = executor.restart(Teardown::Drop).await?;
        assert_eq!(
            executor
                .invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!())
                .await?,
            7
        );
        let result: Result<Option<Vec<u8>>, String> = executor
            .invoke_and_await_typed_with_key(&component, &agent, &key, "cache_get", args)
            .await?;
        assert_eq!(result, Ok(expected));
        assert_eq!(faults.entity_calls("get", "custom"), before + 1);
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let starts = history.starts_of("keyvalue::cache::get");
        assert_eq!(starts.len(), 1);
        let PublicOplogEntry::Start(start) = &starts[0].entry else {
            unreachable!()
        };
        let request = HostRequestKVCacheKey::from_value(
            start.request.as_ref().expect("cache get request").value(),
        )?;
        assert_eq!(request.key, "admission-key");
        assert_eq!(
            start.invocation_id.expect("cache get attribution").anchor,
            history.method_starts("cache_get")[0].oplog_index
        );
        let call = history.call(starts[0].oplog_index);
        assert_eq!(call.ends.len(), 1);
        assert_eq!(call.deliveries.len(), 1);
        assert!(call.cancellations.is_empty());
        let admissions = history.starts_of("keyvalue::cache::get-admission");
        assert_eq!(admissions.len(), 1);
        let admission = history.call(admissions[0].oplog_index);
        assert_eq!(admission.ends.len(), 1);
        assert_eq!(admission.deliveries.len(), 1);
        assert!(admission.cancellations.is_empty());
        assert!(admission.discards.is_empty());
        OplogShape::of(&history).assert_settled();
    }
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_pending_cache_exists_admission_yields_and_replays_exact_values(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for value in [Some(vec![0u8, 255, 17]), Some(vec![]), None] {
        let present = value.is_some();
        let faults = KeyValueStorageFaults::default();
        let wrapped = faults.clone();
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_key_value_storage: Some(Arc::new(move |inner| {
                    Arc::new(FaultInjectingKeyValueStorage::new(inner, wrapped.clone()))
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        if let Some(value) = value {
            executor
                .invoke_and_await_typed::<()>(
                    &component,
                    &agent,
                    "kv_prepare",
                    data_value!(
                        "__golem_wasi_keyvalue_cache".to_string(),
                        "exists-admission-key".to_string(),
                        value
                    ),
                )
                .await?;
        }
        let before = faults.calls("exists");
        let release: PromiseId = executor
            .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
            .await?;
        let sibling_key = IdempotencyKey::fresh();
        let sibling_args = data_value!(release.clone());
        let mut output = executor.make_worker_log_event_stream(&worker).await?;
        let (promise_entered, promise_release) = executor.gate_next_oplog_function_end(
            &worker.agent_id,
            HostFunctionName::GolemApiGetPromiseResult,
            false,
        );
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                &sibling_key,
                "cache_sibling",
                sibling_args.clone(),
            )
            .await?;
        executor
            .complete_promise(&component.environment_id, &release, vec![])
            .await?;
        within(GATE_TIMEOUT, "sibling promise End receipt", promise_entered).await??;
        let mut admission = executor
            .gate_after_next_append(&worker.agent_id, |entry| {
                matches!(
                    entry,
                    OplogEntry::Start {
                        function_name: HostFunctionName::P3KeyvalueCacheExists,
                        ..
                    }
                )
            })
            .await;
        let key = IdempotencyKey::fresh();
        let args = data_value!("exists-admission-key".to_string());
        executor
            .invoke_agent_with_key(&component, &agent, &key, "cache_exists", args.clone())
            .await?;
        within(
            GATE_TIMEOUT,
            "cache exists admission Start",
            admission.entered(),
        )
        .await?;
        assert_eq!(faults.calls("exists"), before);
        let _ = promise_release.send(());
        let progress = output
            .wait_for_stdout("cache sibling added seven\n", GATE_TIMEOUT)
            .await;
        assert_eq!(faults.calls("exists"), before);
        drop(admission);
        progress?;
        assert_eq!(
            executor
                .invoke_and_await_typed_with_key::<u64>(
                    &component,
                    &agent,
                    &sibling_key,
                    "cache_sibling",
                    sibling_args,
                )
                .await?,
            7
        );
        let result: Result<bool, String> = executor
            .invoke_and_await_typed_with_key(&component, &agent, &key, "cache_exists", args.clone())
            .await?;
        assert_eq!(result, Ok(present));
        assert_eq!(faults.calls("exists"), before + 1);
        let executor = executor.restart(Teardown::Drop).await?;
        assert_eq!(
            executor
                .invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!())
                .await?,
            7
        );
        let result: Result<bool, String> = executor
            .invoke_and_await_typed_with_key(&component, &agent, &key, "cache_exists", args)
            .await?;
        assert_eq!(result, Ok(present));
        assert_eq!(faults.calls("exists"), before + 1);
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let starts = history.starts_of("keyvalue::cache::exists");
        assert_eq!(starts.len(), 1);
        let PublicOplogEntry::Start(start) = &starts[0].entry else {
            unreachable!()
        };
        let request = HostRequestKVCacheKey::from_value(
            start
                .request
                .as_ref()
                .expect("cache exists request")
                .value(),
        )?;
        assert_eq!(request.key, "exists-admission-key");
        assert_eq!(
            start
                .invocation_id
                .expect("cache exists attribution")
                .anchor,
            history.method_starts("cache_exists")[0].oplog_index
        );
        let call = history.call(starts[0].oplog_index);
        assert_eq!(call.ends.len(), 1);
        assert_eq!(call.deliveries.len(), 1);
        assert!(call.cancellations.is_empty());
        let admissions = history.starts_of("keyvalue::cache::exists-admission");
        assert_eq!(admissions.len(), 1);
        let PublicOplogEntry::Start(admitted) = &admissions[0].entry else {
            unreachable!()
        };
        assert_eq!(admitted.invocation_id, start.invocation_id);
        assert_eq!(admitted.request, start.request);
        let admission = history.call(admissions[0].oplog_index);
        assert_eq!(admission.ends.len(), 1);
        assert_eq!(admission.deliveries.len(), 1);
        assert!(admission.cancellations.is_empty());
        assert!(admission.discards.is_empty());
        OplogShape::of(&history).assert_settled();
    }
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_pending_cache_get_or_set_admission_yields_and_replays_exact_values(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for value in [Some(vec![0u8, 255, 17, 128, 3]), Some(vec![]), None] {
        let faults = KeyValueStorageFaults::default();
        let wrapped = faults.clone();
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_key_value_storage: Some(Arc::new(move |inner| {
                    Arc::new(FaultInjectingKeyValueStorage::new(inner, wrapped.clone()))
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        if let Some(bytes) = &value {
            executor
                .invoke_and_await_typed::<()>(
                    &component,
                    &agent,
                    "kv_prepare",
                    data_value!(
                        "__golem_wasi_keyvalue_cache".to_string(),
                        "get-or-set-admission-key".to_string(),
                        bytes.clone()
                    ),
                )
                .await?;
        }
        let before = faults.entity_calls("get", "custom");
        let release: PromiseId = executor
            .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
            .await?;
        let sibling_key = IdempotencyKey::fresh();
        let sibling_args = data_value!(release.clone());
        let mut output = executor.make_worker_log_event_stream(&worker).await?;
        let (promise_entered, promise_release) = executor.gate_next_oplog_function_end(
            &worker.agent_id,
            HostFunctionName::GolemApiGetPromiseResult,
            false,
        );
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                &sibling_key,
                "cache_sibling",
                sibling_args.clone(),
            )
            .await?;
        executor
            .complete_promise(&component.environment_id, &release, vec![])
            .await?;
        within(GATE_TIMEOUT, "sibling promise End receipt", promise_entered).await??;
        let mut gate = executor
            .gate_after_next_append(&worker.agent_id, |entry| {
                matches!(
                    entry,
                    OplogEntry::Start {
                        function_name: HostFunctionName::P3KeyvalueCacheGetOrSet,
                        ..
                    }
                )
            })
            .await;
        let key = IdempotencyKey::fresh();
        let args = data_value!("get-or-set-admission-key".to_string());
        executor
            .invoke_agent_with_key(&component, &agent, &key, "cache_get_or_set", args.clone())
            .await?;
        within(
            GATE_TIMEOUT,
            "cache get-or-set admission Start",
            gate.entered(),
        )
        .await?;
        assert_eq!(faults.entity_calls("get", "custom"), before);
        let _ = promise_release.send(());
        let progress = output
            .wait_for_stdout("cache sibling added seven\n", GATE_TIMEOUT)
            .await;
        assert_eq!(faults.entity_calls("get", "custom"), before);
        drop(gate);
        progress?;
        assert_eq!(
            executor
                .invoke_and_await_typed_with_key::<u64>(
                    &component,
                    &agent,
                    &sibling_key,
                    "cache_sibling",
                    sibling_args,
                )
                .await?,
            7
        );
        let result: Result<Option<Vec<u8>>, String> = executor
            .invoke_and_await_typed_with_key(
                &component,
                &agent,
                &key,
                "cache_get_or_set",
                args.clone(),
            )
            .await?;
        assert_eq!(result, Ok(value.clone()));
        assert_eq!(faults.entity_calls("get", "custom"), before + 1);
        let executor = executor.restart(Teardown::Drop).await?;
        assert_eq!(
            executor
                .invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!())
                .await?,
            7
        );
        let result: Result<Option<Vec<u8>>, String> = executor
            .invoke_and_await_typed_with_key(&component, &agent, &key, "cache_get_or_set", args)
            .await?;
        assert_eq!(result, Ok(value));
        assert_eq!(faults.entity_calls("get", "custom"), before + 1);
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let starts = history.starts_of("keyvalue::cache::get-or-set");
        assert_eq!(starts.len(), 1);
        let PublicOplogEntry::Start(start) = &starts[0].entry else {
            unreachable!()
        };
        let request = HostRequestKVCacheKey::from_value(
            start
                .request
                .as_ref()
                .expect("cache get-or-set request")
                .value(),
        )?;
        assert_eq!(request.key, "get-or-set-admission-key");
        assert_eq!(
            start
                .invocation_id
                .expect("cache get-or-set attribution")
                .anchor,
            history.method_starts("cache_get_or_set")[0].oplog_index
        );
        let call = history.call(starts[0].oplog_index);
        assert_eq!(call.ends.len(), 1);
        assert_eq!(call.deliveries.len(), 1);
        assert!(call.cancellations.is_empty());
        let admissions = history.starts_of("keyvalue::cache::get-or-set-admission");
        assert_eq!(admissions.len(), 1);
        let PublicOplogEntry::Start(admitted) = &admissions[0].entry else {
            unreachable!()
        };
        assert_eq!(admitted.invocation_id, start.invocation_id);
        assert_eq!(admitted.request, start.request);
        let admission = history.call(admissions[0].oplog_index);
        assert_eq!(admission.ends.len(), 1);
        assert_eq!(admission.deliveries.len(), 1);
        assert!(admission.cancellations.is_empty());
        assert!(admission.discards.is_empty());
        OplogShape::of(&history).assert_settled();
    }
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_cache_vacancy_fills_after_physical_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let faults = KeyValueStorageFaults::default();
    let wrapped = faults.clone();
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_key_value_storage: Some(Arc::new(move |inner| {
                Arc::new(FaultInjectingKeyValueStorage::new(inner, wrapped.clone()))
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, guest)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let release: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;
    let reads = faults.entity_calls("get", "custom");
    let writes = faults.entity_calls("set", "custom");
    let mut output = executor.make_worker_log_event_stream(&worker).await?;
    let key = IdempotencyKey::fresh();
    let bytes = vec![0u8, 255, 17, 128, 3];
    let args = data_value!(
        "reconstructed-vacancy".to_string(),
        bytes.clone(),
        release.clone()
    );
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &key,
            "cache_fill_after_release",
            args.clone(),
        )
        .await?;
    output
        .wait_for_stdout("cache vacancy acquired before fill\n", GATE_TIMEOUT)
        .await?;
    executor
        .wait_for_status(&worker, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;
    assert_eq!(faults.entity_calls("get", "custom"), reads + 1);
    assert_eq!(faults.entity_calls("set", "custom"), writes);
    let executor = executor.restart(Teardown::Drop).await?;
    executor
        .complete_promise(&component.environment_id, &release, vec![])
        .await?;
    let result: Result<(), String> = within(
        GATE_TIMEOUT,
        "reconstructed vacancy fill",
        executor.invoke_and_await_typed_with_key(
            &component,
            &agent,
            &key,
            "cache_fill_after_release",
            args.clone(),
        ),
    )
    .await??;
    assert_eq!(result, Ok(()));
    assert_eq!(faults.entity_calls("get", "custom"), reads + 1);
    assert_eq!(faults.entity_calls("set", "custom"), writes + 1);
    let actual: Result<Option<Vec<u8>>, String> = executor
        .invoke_and_await_typed(
            &component,
            &agent,
            "kv_get",
            data_value!(
                "__golem_wasi_keyvalue_cache".to_string(),
                "reconstructed-vacancy".to_string()
            ),
        )
        .await?;
    assert_eq!(actual, Ok(Some(bytes)));
    let executor = executor.restart(Teardown::Drop).await?;
    executor
        .invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!())
        .await?;
    let result: Result<(), String> = executor
        .invoke_and_await_typed_with_key(&component, &agent, &key, "cache_fill_after_release", args)
        .await?;
    assert_eq!(result, Ok(()));
    assert_eq!(faults.entity_calls("get", "custom"), reads + 2);
    assert_eq!(faults.entity_calls("set", "custom"), writes + 1);
    executor
        .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    for function in [
        "keyvalue::cache::get-or-set-admission",
        "keyvalue::cache::get-or-set",
        "keyvalue::cache::vacancy::vacancy-fill",
    ] {
        let starts = history.starts_of(function);
        assert_eq!(starts.len(), 1, "{function}");
        assert_eq!(history.call(starts[0].oplog_index).ends.len(), 1);
    }
    OplogShape::of(&history).assert_settled();
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_cache_vacancy_cannot_be_filled_again_after_starting_acquisition(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for phase in ["repeat-pending", "repeat-cancelled"] {
        let faults = KeyValueStorageFaults::default();
        let wrapped = faults.clone();
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_key_value_storage: Some(Arc::new(move |inner| {
                    Arc::new(FaultInjectingKeyValueStorage::new(inner, wrapped.clone()))
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        let cancel: PromiseId = executor
            .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
            .await?;
        let start: PromiseId = executor
            .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
            .await?;
        let repeat: PromiseId = executor
            .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
            .await?;
        executor
            .complete_promise(&component.environment_id, &start, vec![])
            .await?;
        let mut gate = executor
            .gate_after_next_append(&worker.agent_id, |entry| {
                matches!(
                    entry,
                    OplogEntry::Start {
                        function_name: HostFunctionName::P3KeyvalueCacheVacancyFill,
                        ..
                    }
                )
            })
            .await;
        let mut output = executor.make_worker_log_event_stream(&worker).await?;
        let key = IdempotencyKey::fresh();
        let args = data_value!(
            "repeat-fill".to_string(),
            phase.to_string(),
            cancel.clone(),
            Some(start),
            Some(repeat.clone())
        );
        let writes = faults.entity_calls("set", "custom");
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                &key,
                "drop_cache_vacancy_fill",
                args.clone(),
            )
            .await?;
        within(
            GATE_TIMEOUT,
            "first fill acquisition pending",
            gate.entered(),
        )
        .await?;
        executor
            .complete_promise(&component.environment_id, &cancel, vec![])
            .await?;
        if phase == "repeat-cancelled" {
            let dropped = output
                .wait_for_stdout("cache acquisition dropped before repeat\n", GATE_TIMEOUT)
                .await;
            drop(gate);
            dropped?;
            poll_until(
                GATE_TIMEOUT,
                POLL_INTERVAL,
                "first fill cancellation recorded",
                || async {
                    executor.commit_oplog(&worker.agent_id).await?;
                    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                    let starts = history.starts_of("keyvalue::cache::vacancy::vacancy-fill");
                    assert_eq!(starts.len(), 1);
                    Ok(
                        if history.call(starts[0].oplog_index).cancellations.len() == 1 {
                            Ok(())
                        } else {
                            Err("fill cancellation is pending".to_string())
                        },
                    )
                },
            )
            .await?;
            executor
                .complete_promise(&component.environment_id, &repeat, vec![])
                .await?;
            output
                .wait_for_stdout("cache vacancy fill repeated\n", GATE_TIMEOUT)
                .await?;
        } else {
            let progress = output
                .wait_for_stdout("cache vacancy fill repeated\n", GATE_TIMEOUT)
                .await;
            assert_eq!(faults.entity_calls("set", "custom"), writes);
            drop(gate);
            progress?;
        }
        let result = executor
            .invoke_and_await_agent_with_key(
                &component,
                &agent,
                &key,
                "drop_cache_vacancy_fill",
                args,
            )
            .await;
        assert_worker_error!(
            result.expect_err("a second fill acquisition must trap"),
            WorkerExecutorError::InvocationFailed { error, .. }
                if error.message().contains("vacancy is already filled")
        );
        executor.commit_oplog(&worker.agent_id).await?;
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        assert_eq!(
            history
                .starts_of("keyvalue::cache::vacancy::vacancy-fill")
                .len(),
            1
        );
        assert_eq!(
            history
                .starts_of("keyvalue::cache::vacancy::vacancy-fill-admission")
                .len(),
            1
        );
        assert_eq!(faults.entity_calls("set", "custom"), writes);
    }
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_delivered_cache_fill_writes_only_when_its_outgoing_is_dropped(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for bytes in [vec![0u8, 255, 17, 128, 3], vec![]] {
        let faults = KeyValueStorageFaults::default();
        let wrapped = faults.clone();
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_key_value_storage: Some(Arc::new(move |inner| {
                    Arc::new(FaultInjectingKeyValueStorage::new(inner, wrapped.clone()))
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        let release: PromiseId = executor
            .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
            .await?;
        let mut output = executor.make_worker_log_event_stream(&worker).await?;
        let key = IdempotencyKey::fresh();
        let args = data_value!("held-fill".to_string(), bytes.clone(), release.clone());
        let writes = faults.entity_calls("set", "custom");
        executor
            .invoke_agent_with_key(&component, &agent, &key, "cache_fill_held", args.clone())
            .await?;
        output
            .wait_for_stdout("cache fill outgoing held\n", GATE_TIMEOUT)
            .await?;
        assert_eq!(faults.entity_calls("set", "custom"), writes);
        executor.commit_oplog(&worker.agent_id).await?;
        let prefix = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let admissions = prefix.starts_of("keyvalue::cache::vacancy::vacancy-fill-admission");
        assert_eq!(admissions.len(), 1);
        assert_eq!(prefix.call(admissions[0].oplog_index).deliveries.len(), 1);
        let operations = prefix.starts_of("keyvalue::cache::vacancy::vacancy-fill");
        assert_eq!(operations.len(), 1);
        let operation_index = operations[0].oplog_index;
        assert!(prefix.call(operation_index).ends.is_empty());

        let executor = executor.restart(Teardown::Drop).await?;
        assert_eq!(
            executor
                .invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!())
                .await?,
            0
        );
        let absent: Result<Option<Vec<u8>>, String> = executor
            .invoke_and_await_typed(
                &component,
                &agent,
                "kv_get",
                data_value!(
                    "__golem_wasi_keyvalue_cache".to_string(),
                    "held-fill".to_string()
                ),
            )
            .await?;
        assert_eq!(absent, Ok(None));
        assert_eq!(faults.entity_calls("set", "custom"), writes);
        executor
            .complete_promise(&component.environment_id, &release, vec![])
            .await?;
        let result: Result<(), String> = within(
            GATE_TIMEOUT,
            "held outgoing dropped after reconstruction",
            executor.invoke_and_await_typed_with_key(
                &component,
                &agent,
                &key,
                "cache_fill_held",
                args.clone(),
            ),
        )
        .await??;
        assert_eq!(result, Ok(()));
        poll_until(
            GATE_TIMEOUT,
            POLL_INTERVAL,
            "reconstructed outgoing fill completed",
            || async {
                executor.commit_oplog(&worker.agent_id).await?;
                let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                Ok(if history.call(operation_index).ends.len() == 1 {
                    Ok(())
                } else {
                    Err("deferred fill is pending".to_string())
                })
            },
        )
        .await?;
        assert_eq!(faults.entity_calls("set", "custom"), writes + 1);
        let actual: Result<Option<Vec<u8>>, String> = executor
            .invoke_and_await_typed(
                &component,
                &agent,
                "kv_get",
                data_value!(
                    "__golem_wasi_keyvalue_cache".to_string(),
                    "held-fill".to_string()
                ),
            )
            .await?;
        assert_eq!(actual, Ok(Some(bytes)));
        let reads = faults.entity_calls("get", "custom");
        let executor = executor.restart(Teardown::Drop).await?;
        executor
            .invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!())
            .await?;
        let result: Result<(), String> = executor
            .invoke_and_await_typed_with_key(&component, &agent, &key, "cache_fill_held", args)
            .await?;
        assert_eq!(result, Ok(()));
        assert_eq!(faults.entity_calls("set", "custom"), writes + 1);
        assert_eq!(faults.entity_calls("get", "custom"), reads);
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        assert_eq!(
            history
                .starts_of("keyvalue::cache::vacancy::vacancy-fill")
                .len(),
            1
        );
        assert_eq!(history.call(operation_index).ends.len(), 1);
        OplogShape::of(&history).assert_settled();
    }
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_pending_cache_vacancy_fill_admission_yields_and_replays_exact_bytes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for bytes in [vec![0u8, 255, 17, 128, 3], vec![]] {
        let faults = KeyValueStorageFaults::default();
        let wrapped = faults.clone();
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_key_value_storage: Some(Arc::new(move |inner| {
                    Arc::new(FaultInjectingKeyValueStorage::new(inner, wrapped.clone()))
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        let bucket = "__golem_wasi_keyvalue_cache".to_string();
        executor
            .invoke_and_await_typed::<()>(
                &component,
                &agent,
                "kv_prepare",
                data_value!(bucket.clone(), "untouched".to_string(), vec![91u8, 8]),
            )
            .await?;
        let writes = faults.entity_calls("set", "custom");
        let fill_release: PromiseId = executor
            .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
            .await?;
        let sibling_release: PromiseId = executor
            .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
            .await?;
        let mut output = executor.make_worker_log_event_stream(&worker).await?;
        let fill_key = IdempotencyKey::fresh();
        let fill_args = data_value!(
            "fill-admission-key".to_string(),
            bytes.clone(),
            fill_release.clone()
        );
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                &fill_key,
                "cache_fill_after_release",
                fill_args.clone(),
            )
            .await?;
        output
            .wait_for_stdout("cache vacancy acquired before fill\n", GATE_TIMEOUT)
            .await?;
        let sibling_key = IdempotencyKey::fresh();
        let sibling_args = data_value!(sibling_release.clone());
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                &sibling_key,
                "cache_sibling",
                sibling_args.clone(),
            )
            .await?;
        let sibling_promise_start = poll_until(
            GATE_TIMEOUT,
            POLL_INTERVAL,
            "sibling promise Start",
            || async {
                executor.commit_oplog(&worker.agent_id).await?;
                let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                let Some(method) = history.method_starts("cache_sibling").first().copied() else {
                    return Ok(Err("cache sibling has not started".to_string()));
                };
                Ok(history
                    .starts_of("golem::api::get_promise_result")
                    .into_iter()
                    .find(|entry| match &entry.entry {
                        PublicOplogEntry::Start(start) => start
                            .invocation_id
                            .is_some_and(|id| id.anchor == method.oplog_index),
                        _ => false,
                    })
                    .map(|entry| entry.oplog_index)
                    .ok_or_else(|| "cache sibling promise has not started".to_string()))
            },
        )
        .await?;
        let (promise_entered, promise_release) = executor.gate_oplog_function_end_at(
            &worker.agent_id,
            HostFunctionName::GolemApiGetPromiseResult,
            sibling_promise_start,
            false,
        );
        executor
            .complete_promise(&component.environment_id, &sibling_release, vec![])
            .await?;
        within(GATE_TIMEOUT, "sibling promise End receipt", promise_entered).await??;
        let mut gate = executor
            .gate_after_next_append(&worker.agent_id, |entry| {
                matches!(
                    entry,
                    OplogEntry::Start {
                        function_name: HostFunctionName::P3KeyvalueCacheVacancyFill,
                        ..
                    }
                )
            })
            .await;
        executor
            .complete_promise(&component.environment_id, &fill_release, vec![])
            .await?;
        within(GATE_TIMEOUT, "cache vacancy fill Start", gate.entered()).await?;
        assert_eq!(faults.entity_calls("set", "custom"), writes);
        let _ = promise_release.send(());
        let progress = output
            .wait_for_stdout("cache sibling added seven\n", GATE_TIMEOUT)
            .await;
        assert_eq!(faults.entity_calls("set", "custom"), writes);
        drop(gate);
        progress?;
        assert_eq!(
            executor
                .invoke_and_await_typed_with_key::<u64>(
                    &component,
                    &agent,
                    &sibling_key,
                    "cache_sibling",
                    sibling_args,
                )
                .await?,
            7
        );
        let result: Result<(), String> = executor
            .invoke_and_await_typed_with_key(
                &component,
                &agent,
                &fill_key,
                "cache_fill_after_release",
                fill_args.clone(),
            )
            .await?;
        assert_eq!(result, Ok(()));
        assert_eq!(faults.entity_calls("set", "custom"), writes + 1);
        let reads = faults.entity_calls("get", "custom");
        let executor = executor.restart(Teardown::Drop).await?;
        assert_eq!(
            within(
                GATE_TIMEOUT,
                "cache fill completed replay reaches a new invocation",
                executor.invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!()),
            )
            .await??,
            7
        );
        let result: Result<(), String> = within(
            GATE_TIMEOUT,
            "completed cache fill result lookup",
            executor.invoke_and_await_typed_with_key(
                &component,
                &agent,
                &fill_key,
                "cache_fill_after_release",
                fill_args,
            ),
        )
        .await??;
        assert_eq!(result, Ok(()));
        assert_eq!(faults.entity_calls("set", "custom"), writes + 1);
        assert_eq!(faults.entity_calls("get", "custom"), reads);
        for (key, expected) in [("fill-admission-key", bytes), ("untouched", vec![91u8, 8])] {
            let actual: Result<Option<Vec<u8>>, String> = within(
                GATE_TIMEOUT,
                format!("cache fill readback of {key}"),
                executor.invoke_and_await_typed(
                    &component,
                    &agent,
                    "kv_get",
                    data_value!(bucket.clone(), key.to_string()),
                ),
            )
            .await??;
            assert_eq!(actual, Ok(Some(expected)));
        }
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let starts = history.starts_of("keyvalue::cache::vacancy::vacancy-fill");
        assert_eq!(starts.len(), 1);
        assert_eq!(history.call(starts[0].oplog_index).ends.len(), 1);
        let admissions = history.starts_of("keyvalue::cache::vacancy::vacancy-fill-admission");
        assert_eq!(admissions.len(), 1);
        let PublicOplogEntry::Start(operation) = &starts[0].entry else {
            unreachable!()
        };
        let PublicOplogEntry::Start(admission) = &admissions[0].entry else {
            unreachable!()
        };
        let request = HostRequestKVCacheKeyAndTtl::from_value(
            operation
                .request
                .as_ref()
                .expect("cache fill request")
                .value(),
        )?;
        assert_eq!(request.key, "fill-admission-key");
        assert_eq!(request.ttl_ms, Some(73001));
        assert_eq!(admission.request, operation.request);
        assert_eq!(admission.invocation_id, operation.invocation_id);
        assert_eq!(
            operation
                .invocation_id
                .expect("cache fill attribution")
                .anchor,
            history.method_starts("cache_fill_after_release")[0].oplog_index
        );
        let admission = history.call(admissions[0].oplog_index);
        assert_eq!(admission.ends.len(), 1);
        assert_eq!(admission.deliveries.len(), 1);
        assert!(admission.cancellations.is_empty());
        assert!(admission.discards.is_empty());
        OplogShape::of(&history).assert_settled();
    }
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_pending_websocket_connect_yields_and_replays_without_a_second_handshake(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("ws://{}/", listener.local_addr()?);
    let connections = Arc::new(AtomicUsize::new(0));
    let _peer = AbortOnDropHandle::new(tokio::spawn({
        let connections = connections.clone();
        async move {
            while let Ok((stream, _)) = listener.accept().await {
                connections.fetch_add(1, Ordering::SeqCst);
                let connection = tokio_tungstenite::accept_async(stream).await;
                drop(connection);
            }
        }
    }));
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, guest)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let connect_release: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;
    let sibling_release: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;
    let mut output = executor.make_worker_log_event_stream(&worker).await?;
    let key = IdempotencyKey::fresh();
    let args = data_value!(url.clone(), connect_release.clone());
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &key,
            "websocket_connect_after_release",
            args.clone(),
        )
        .await?;
    output
        .wait_for_stdout("websocket ready before connect\n", GATE_TIMEOUT)
        .await?;
    let sibling_key = IdempotencyKey::fresh();
    let sibling_args = data_value!(sibling_release.clone());
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &sibling_key,
            "cache_sibling",
            sibling_args.clone(),
        )
        .await?;
    let sibling_start = poll_until(
        GATE_TIMEOUT,
        POLL_INTERVAL,
        "websocket sibling promise Start",
        || async {
            executor.commit_oplog(&worker.agent_id).await?;
            let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            let Some(method) = history.method_starts("cache_sibling").first().copied() else {
                return Ok(Err("websocket sibling has not started".to_string()));
            };
            Ok(history
                .starts_of("golem::api::get_promise_result")
                .into_iter()
                .find(|entry| match &entry.entry {
                    PublicOplogEntry::Start(start) => start
                        .invocation_id
                        .is_some_and(|id| id.anchor == method.oplog_index),
                    _ => false,
                })
                .map(|entry| entry.oplog_index)
                .ok_or_else(|| "websocket sibling promise has not started".to_string()))
        },
    )
    .await?;
    let (sibling_entered, sibling_receipt) = executor.gate_oplog_function_end_at(
        &worker.agent_id,
        HostFunctionName::GolemApiGetPromiseResult,
        sibling_start,
        false,
    );
    executor
        .complete_promise(&component.environment_id, &sibling_release, vec![])
        .await?;
    within(
        GATE_TIMEOUT,
        "websocket sibling End receipt",
        sibling_entered,
    )
    .await??;
    let mut gate = executor
        .gate_after_next_append(&worker.agent_id, |entry| {
            matches!(
                entry,
                OplogEntry::Start {
                    function_name: HostFunctionName::WebsocketClientConnect,
                    ..
                }
            )
        })
        .await;
    executor
        .complete_promise(&component.environment_id, &connect_release, vec![])
        .await?;
    within(GATE_TIMEOUT, "websocket connect Start", gate.entered()).await?;
    assert_eq!(connections.load(Ordering::SeqCst), 0);
    let _ = sibling_receipt.send(());
    let progress = output
        .wait_for_stdout("cache sibling added seven\n", GATE_TIMEOUT)
        .await;
    assert_eq!(connections.load(Ordering::SeqCst), 0);
    drop(gate);
    progress?;
    let result: Result<(), String> = executor
        .invoke_and_await_typed_with_key(
            &component,
            &agent,
            &key,
            "websocket_connect_after_release",
            args.clone(),
        )
        .await?;
    assert_eq!(result, Ok(()));
    assert_eq!(connections.load(Ordering::SeqCst), 1);
    assert_eq!(
        executor
            .invoke_and_await_typed_with_key::<u64>(
                &component,
                &agent,
                &sibling_key,
                "cache_sibling",
                sibling_args,
            )
            .await?,
        7
    );
    let executor = executor.restart(Teardown::Drop).await?;
    assert_eq!(
        within(
            GATE_TIMEOUT,
            "completed websocket replay and sibling state",
            executor.invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!()),
        )
        .await??,
        7
    );
    let replayed: Result<(), String> = executor
        .invoke_and_await_typed_with_key(
            &component,
            &agent,
            &key,
            "websocket_connect_after_release",
            args,
        )
        .await?;
    assert_eq!(replayed, Ok(()));
    assert_eq!(connections.load(Ordering::SeqCst), 1);
    executor
        .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let starts = history.starts_of("golem:websocket/client::connect");
    assert_eq!(starts.len(), 1);
    let PublicOplogEntry::Start(start) = &starts[0].entry else {
        unreachable!()
    };
    assert_eq!(
        start.invocation_id.expect("connect attribution").anchor,
        history.method_starts("websocket_connect_after_release")[0].oplog_index
    );
    let request = HostRequestWebsocketConnect::from_value(
        start.request.as_ref().expect("connect request").value(),
    )?;
    assert_eq!(request.url, url);
    assert_eq!(request.headers, None);
    assert_eq!(
        request.reconstruction_policy,
        SerializableWebsocketReconstructionPolicy::ReportConnectionLoss
    );
    let call = history.call(starts[0].oplog_index);
    assert_eq!(call.ends.len(), 1);
    assert_eq!(call.deliveries.len(), 1);
    assert!(call.cancellations.is_empty());
    OplogShape::of(&history).assert_settled();
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn dropping_websocket_connect_releases_its_socket_and_only_pool_permit(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for phase in ["start", "handshake", "end"] {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("ws://{}/", listener.local_addr()?);
        let (accepted_send, accepted) = oneshot::channel();
        let (handshake_send, handshake) = oneshot::channel();
        let (closed_send, closed) = oneshot::channel();
        let _peer = AbortOnDropHandle::new(tokio::spawn(async move {
            let (stream, _) = listener.accept().await?;
            let _ = accepted_send.send(());
            let _ = handshake.await;
            let mut connection = tokio_tungstenite::accept_async(stream).await?;
            while let Some(frame) = connection.next().await {
                if frame.is_err() {
                    break;
                }
            }
            let _ = closed_send.send(());
            anyhow::Ok(())
        }));
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides::configured(|config| config.max_websocket_connections = 1),
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        let cancel: PromiseId = executor
            .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
            .await?;
        let mut output = executor.make_worker_log_event_stream(&worker).await?;
        let key = IdempotencyKey::fresh();
        let args = data_value!(url, phase == "start", cancel.clone());
        let mut gate = executor
            .gate_after_next_append(&worker.agent_id, |entry| {
                matches!(
                    entry,
                    OplogEntry::Start {
                        function_name: HostFunctionName::WebsocketClientConnect,
                        ..
                    }
                )
            })
            .await;
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                &key,
                "drop_pending_websocket_connect",
                args.clone(),
            )
            .await?;
        within(GATE_TIMEOUT, "dropped connect Start", gate.entered()).await?;
        let end_gate = if phase == "end" {
            Some(executor.gate_next_call_end(&worker.agent_id, true).await)
        } else {
            None
        };
        if phase != "start" {
            drop(gate);
            within(GATE_TIMEOUT, "connect TCP accept", accepted).await??;
            if let Some(mut end_gate) = end_gate {
                let _ = handshake_send.send(());
                within(GATE_TIMEOUT, "dropped connect End", end_gate.entered()).await?;
                executor
                    .complete_promise(&component.environment_id, &cancel, vec![])
                    .await?;
                let dropped = output
                    .wait_for_stdout("websocket connect future dropped\n", GATE_TIMEOUT)
                    .await;
                drop(end_gate);
                dropped?;
            } else {
                executor
                    .complete_promise(&component.environment_id, &cancel, vec![])
                    .await?;
                let dropped = output
                    .wait_for_stdout("websocket connect future dropped\n", GATE_TIMEOUT)
                    .await;
                let _ = handshake_send.send(());
                dropped?;
            }
        } else {
            let dropped = output
                .wait_for_stdout("websocket connect future dropped\n", GATE_TIMEOUT)
                .await;
            drop(gate);
            let _ = handshake_send.send(());
            dropped?;
        }
        assert!(
            !within(
                GATE_TIMEOUT,
                "dropped connect invocation result",
                executor.invoke_and_await_typed_with_key::<bool>(
                    &component,
                    &agent,
                    &key,
                    "drop_pending_websocket_connect",
                    args,
                ),
            )
            .await??
        );
        assert!(executor.worker_is_loaded(&worker).await, "{phase}");
        within(GATE_TIMEOUT, "discarded socket closes at the peer", closed).await??;
        let pool = executor.websocket_connection_pool().expect("captured pool");
        let permit = within(
            GATE_TIMEOUT,
            "only connection permit is released",
            pool.acquire(),
        )
        .await??;
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        assert!(executor.worker_is_loaded(&worker).await, "{phase}");
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let starts = history.starts_of("golem:websocket/client::connect");
        assert_eq!(starts.len(), 1, "{phase}");
        let call = history.call(starts[0].oplog_index);
        assert_eq!(call.ends.len(), 1, "{phase}");
        assert!(call.cancellations.is_empty(), "{phase}");
        assert!(call.deliveries.is_empty(), "{phase}");
        assert_eq!(call.discards.len(), 1, "{phase}");
        OplogShape::of(&history).assert_settled();
        drop(permit);
    }
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_pending_secret_reveal_yields_and_replays_the_selected_revision(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let secrets = Arc::new(TestEnvironmentStateService::default());
    let plaintext = "snapshot-secret-value";
    let digest = "c9eed3660ac3700afe55aea22b486bf7e3cad726b90778ce4428f9bb472b8490";
    let mut secret = AgentSecret {
        id: AgentSecretId::new(),
        owner: AgentSecretOwner::Environment,
        destinations: vec![],
        environment_id: context.default_environment_id,
        path: CanonicalAgentSecretPath(vec!["revealPath".to_string()]),
        revision: AgentSecretRevision::INITIAL,
        secret_type: SchemaGraph::anonymous(SchemaType::string()),
        secret_value: Some(SchemaValue::String(plaintext.to_string())),
    };
    secrets.set_agent_secret(secret.clone());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::default().with_environment_state(&secrets),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, guest)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let reveal_release: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;
    let sibling_release: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;
    let mut output = executor.make_worker_log_event_stream(&worker).await?;
    let resolved_at = jiff::Timestamp::now();
    let args = build_input_record(vec![
        TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::secret(Default::default())),
            SchemaValue::Secret(SecretValuePayload {
                secret_id: secret.id.0,
                environment_id: context.default_environment_id.0.into(),
                owner: SecretOwner::Environment,
                config_key: Some(secret.path.0.clone()),
                resolved_at,
                category: None,
            }),
        ),
        reveal_release.into_typed_schema_value()?,
    ])?;
    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &key,
            "reveal_secret_after_release",
            args.clone(),
        )
        .await?;
    output
        .wait_for_stdout("secret handle ready before reveal\n", GATE_TIMEOUT)
        .await?;
    let sibling_key = IdempotencyKey::fresh();
    let sibling_args = data_value!(sibling_release.clone());
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &sibling_key,
            "cache_sibling",
            sibling_args.clone(),
        )
        .await?;
    let sibling_start = poll_until(
        GATE_TIMEOUT,
        POLL_INTERVAL,
        "secret sibling promise Start",
        || async {
            executor.commit_oplog(&worker.agent_id).await?;
            let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            let Some(method) = history.method_starts("cache_sibling").first().copied() else {
                return Ok(Err("secret sibling has not started".to_string()));
            };
            Ok(history
                .starts_of("golem::api::get_promise_result")
                .into_iter()
                .find(|entry| match &entry.entry {
                    PublicOplogEntry::Start(start) => start
                        .invocation_id
                        .is_some_and(|id| id.anchor == method.oplog_index),
                    _ => false,
                })
                .map(|entry| entry.oplog_index)
                .ok_or_else(|| "secret sibling promise has not started".to_string()))
        },
    )
    .await?;
    let (sibling_entered, sibling_receipt) = executor.gate_oplog_function_end_at(
        &worker.agent_id,
        HostFunctionName::GolemApiGetPromiseResult,
        sibling_start,
        false,
    );
    executor
        .complete_promise(&component.environment_id, &sibling_release, vec![])
        .await?;
    within(GATE_TIMEOUT, "secret sibling End receipt", sibling_entered).await??;
    let mut gate = executor
        .gate_after_next_append(&worker.agent_id, |entry| {
            matches!(
                entry,
                OplogEntry::Start {
                    function_name: HostFunctionName::GolemSecretsReveal,
                    ..
                }
            )
        })
        .await;
    executor
        .complete_promise(&component.environment_id, &reveal_release, vec![])
        .await?;
    within(GATE_TIMEOUT, "secret reveal Start", gate.entered()).await?;
    assert_eq!(secrets.agent_secret_revision_calls(), 0);
    let _ = sibling_receipt.send(());
    let progress = output
        .wait_for_stdout("cache sibling added seven\n", GATE_TIMEOUT)
        .await;
    assert_eq!(secrets.agent_secret_revision_calls(), 0);
    drop(gate);
    progress?;
    let result: Result<String, String> = executor
        .invoke_and_await_typed_with_key(
            &component,
            &agent,
            &key,
            "reveal_secret_after_release",
            args.clone(),
        )
        .await?;
    assert_eq!(result, Ok(digest.to_string()));
    assert_eq!(
        executor
            .invoke_and_await_typed_with_key::<u64>(
                &component,
                &agent,
                &sibling_key,
                "cache_sibling",
                sibling_args,
            )
            .await?,
        7
    );
    assert_eq!(
        secrets.agent_secret_revision_lookups(),
        vec![(
            AgentSecretRevisionSelector::Current,
            AgentSecretReadMode::Live
        )]
    );
    secret.revision = secret.revision.next()?;
    secret.secret_value = Some(SchemaValue::String("rotated-different-value".to_string()));
    secrets.set_agent_secret(secret.clone());
    let executor = executor.restart(Teardown::Drop).await?;
    assert_eq!(
        within(
            GATE_TIMEOUT,
            "completed secret replay and sibling state",
            executor.invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!()),
        )
        .await??,
        7
    );
    let replayed: Result<String, String> = executor
        .invoke_and_await_typed_with_key(
            &component,
            &agent,
            &key,
            "reveal_secret_after_release",
            args,
        )
        .await?;
    assert_eq!(replayed, Ok(digest.to_string()));
    assert_eq!(
        secrets.agent_secret_revision_lookups(),
        vec![
            (
                AgentSecretRevisionSelector::Current,
                AgentSecretReadMode::Live
            ),
            (
                AgentSecretRevisionSelector::Fixed(AgentSecretRevision::INITIAL),
                AgentSecretReadMode::Historical,
            ),
        ]
    );
    executor
        .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let starts = history.starts_of("golem::secrets::reveal::reveal");
    assert_eq!(starts.len(), 1);
    let PublicOplogEntry::Start(start) = &starts[0].entry else {
        unreachable!()
    };
    let request = HostRequestSecretReveal::from_value(
        start
            .request
            .as_ref()
            .expect("secret reveal request")
            .value(),
    )?;
    assert_eq!(request.identity.secret_id, secret.id.0);
    assert_eq!(request.identity.environment_id, secret.environment_id);
    assert_eq!(request.identity.owner, SecretOwner::Environment);
    assert_eq!(
        request.expected_type,
        SchemaGraph::anonymous(SchemaType::string())
    );
    assert_eq!(
        start
            .invocation_id
            .expect("secret reveal attribution")
            .anchor,
        history.method_starts("reveal_secret_after_release")[0].oplog_index
    );
    let call = history.call(starts[0].oplog_index);
    assert_eq!(call.ends.len(), 1);
    assert_eq!(call.deliveries.len(), 1);
    assert!(call.cancellations.is_empty());
    let PublicOplogEntry::End(end) = &call.ends[0].entry else {
        unreachable!()
    };
    let response = HostResponseSecretRevealed::from_value(
        end.response
            .as_ref()
            .expect("secret reveal response")
            .value(),
    )?;
    assert_eq!(response.secret_id, secret.id.0);
    assert_eq!(response.resolved_at, resolved_at.into());
    assert_eq!(response.result, Ok(AgentSecretRevision::INITIAL));
    assert_eq!(response.audit.calling_agent, worker.agent_id);
    assert_eq!(response.audit.config_key, Some(secret.path.0));
    assert!(!serde_json::to_string(&history)?.contains(plaintext));
    OplogShape::of(&history).assert_settled();
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_persisted_secret_reveal_selects_only_an_unfinished_revision(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for prefix in [
        "start-restart",
        "end-live",
        "end-restart",
        "drop-start",
        "drop-end",
    ] {
        let dropping = prefix.starts_with("drop-");
        let context = TestContext::new(last_unique_id);
        let secrets = Arc::new(TestEnvironmentStateService::default());
        let mut secret = AgentSecret {
            id: AgentSecretId::new(),
            owner: AgentSecretOwner::Environment,
            destinations: vec![],
            environment_id: context.default_environment_id,
            path: CanonicalAgentSecretPath(vec!["revealPath".to_string()]),
            revision: AgentSecretRevision::INITIAL,
            secret_type: SchemaGraph::anonymous(SchemaType::string()),
            secret_value: Some(SchemaValue::String("snapshot-secret-value".to_string())),
        };
        secrets.set_agent_secret(secret.clone());
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides::default().with_environment_state(&secrets),
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        let release: PromiseId = executor
            .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
            .await?;
        if !dropping {
            executor
                .complete_promise(&component.environment_id, &release, vec![])
                .await?;
        }
        let secret_argument = TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::secret(Default::default())),
            SchemaValue::Secret(SecretValuePayload {
                secret_id: secret.id.0,
                environment_id: context.default_environment_id.0.into(),
                owner: SecretOwner::Environment,
                config_key: Some(secret.path.0.clone()),
                resolved_at: jiff::Timestamp::now(),
                category: None,
            }),
        );
        let args = if dropping {
            build_input_record(vec![
                secret_argument,
                (prefix == "drop-start").into_typed_schema_value()?,
                release.clone().into_typed_schema_value()?,
            ])?
        } else {
            build_input_record(vec![
                secret_argument,
                release.clone().into_typed_schema_value()?,
            ])?
        };
        let method = if dropping {
            "drop_pending_secret_reveal"
        } else {
            "reveal_secret_after_release"
        };
        let mut output = executor.make_worker_log_event_stream(&worker).await?;
        let mut gate = executor
            .gate_after_next_append(&worker.agent_id, |entry| {
                matches!(
                    entry,
                    OplogEntry::Start {
                        function_name: HostFunctionName::GolemSecretsReveal,
                        ..
                    }
                )
            })
            .await;
        let key = IdempotencyKey::fresh();
        executor
            .invoke_agent_with_key(&component, &agent, &key, method, args.clone())
            .await?;
        within(GATE_TIMEOUT, "persisted reveal Start", gate.entered()).await?;
        assert_eq!(secrets.agent_secret_revision_calls(), 0);
        let has_end = matches!(prefix, "end-live" | "end-restart" | "drop-end");
        if has_end {
            let end_gate = executor.gate_next_call_end(&worker.agent_id, true).await;
            drop(gate);
            gate = end_gate;
            within(GATE_TIMEOUT, "persisted reveal End", gate.entered()).await?;
        }
        executor.commit_oplog(&worker.agent_id).await?;
        let before = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let starts = before.starts_of("golem::secrets::reveal::reveal");
        assert_eq!(starts.len(), 1);
        let start = starts[0].oplog_index;
        if has_end {
            assert_eq!(gate.start_index(), start);
        }
        let call = before.call(start);
        assert_eq!(call.ends.len(), usize::from(has_end));
        assert!(call.deliveries.is_empty());
        assert!(call.discards.is_empty());
        assert!(call.cancellations.is_empty());
        assert_eq!(secrets.agent_secret_revision_calls(), usize::from(has_end));
        if dropping {
            if prefix == "drop-end" {
                executor
                    .complete_promise(&component.environment_id, &release, vec![])
                    .await?;
            }
            let dropped = output
                .wait_for_stdout("secret reveal future dropped\n", GATE_TIMEOUT)
                .await;
            drop(gate);
            dropped?;
            within(
                GATE_TIMEOUT,
                "discarded reveal settles without another invocation",
                executor.wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT),
            )
            .await??;
            assert!(
                !within(
                    GATE_TIMEOUT,
                    "discarded reveal result",
                    executor.invoke_and_await_typed_with_key::<bool>(
                        &component,
                        &agent,
                        &key,
                        method,
                        args.clone()
                    )
                )
                .await??
            );
            assert_eq!(
                secrets.agent_secret_revision_lookups(),
                vec![(
                    AgentSecretRevisionSelector::Current,
                    AgentSecretReadMode::Live
                )]
            );
            secret.revision = secret.revision.next()?;
            secret.secret_value = Some(SchemaValue::String("abc".to_string()));
            secrets.set_agent_secret(secret);
            let executor = executor.restart(Teardown::Drop).await?;
            assert_eq!(
                within(
                    GATE_TIMEOUT,
                    "discarded reveal replay",
                    executor.invoke_and_await_typed::<u64>(
                        &component,
                        &agent,
                        "total",
                        data_value!()
                    )
                )
                .await??,
                0
            );
            assert!(
                !within(
                    GATE_TIMEOUT,
                    "discarded reveal replay result",
                    executor.invoke_and_await_typed_with_key::<bool>(
                        &component, &agent, &key, method, args
                    )
                )
                .await??
            );
            let lookups = secrets.agent_secret_revision_lookups();
            assert!(lookups.starts_with(&[(
                AgentSecretRevisionSelector::Current,
                AgentSecretReadMode::Live,
            )]));
            for lookup in &lookups[1..] {
                assert_eq!(
                    *lookup,
                    (
                        AgentSecretRevisionSelector::Fixed(AgentSecretRevision::INITIAL),
                        AgentSecretReadMode::Historical,
                    )
                );
            }
            executor
                .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
                .await?;
            let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            assert_eq!(history.starts_of("golem::secrets::reveal::reveal").len(), 1);
            let call = history.call(start);
            assert_eq!(call.ends.len(), 1);
            assert_eq!(call.discards.len(), 1);
            assert!(call.deliveries.is_empty());
            assert!(call.cancellations.is_empty());
            assert!(!serde_json::to_string(&history)?.contains("snapshot-secret-value"));
            OplogShape::of(&history).assert_settled();
            continue;
        }
        secret.revision = secret.revision.next()?;
        secret.secret_value = Some(SchemaValue::String("abc".to_string()));
        secrets.set_agent_secret(secret.clone());
        let executor = if prefix == "end-live" {
            drop(gate);
            executor
        } else {
            executor.crash_at_gate(gate).await?
        };
        let result: Result<String, String> = within(
            GATE_TIMEOUT,
            "reveal result after revision rotation",
            executor.invoke_and_await_typed_with_key(
                &component,
                &agent,
                &key,
                "reveal_secret_after_release",
                args,
            ),
        )
        .await??;
        let digest = if has_end {
            "c9eed3660ac3700afe55aea22b486bf7e3cad726b90778ce4428f9bb472b8490"
        } else {
            "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85"
        };
        assert_eq!(result, Ok(digest.to_string()), "{prefix}");
        let mut lookups = vec![(
            AgentSecretRevisionSelector::Current,
            AgentSecretReadMode::Live,
        )];
        if prefix == "end-restart" {
            lookups.push((
                AgentSecretRevisionSelector::Fixed(AgentSecretRevision::INITIAL),
                AgentSecretReadMode::Historical,
            ));
        }
        assert_eq!(secrets.agent_secret_revision_lookups(), lookups, "{prefix}");
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let starts = history.starts_of("golem::secrets::reveal::reveal");
        assert_eq!(starts.len(), 1);
        assert_eq!(starts[0].oplog_index, start);
        let call = history.call(start);
        assert_eq!(call.ends.len(), 1);
        assert_eq!(call.deliveries.len(), 1);
        assert!(call.discards.is_empty());
        assert!(call.cancellations.is_empty());
        let PublicOplogEntry::End(end) = &call.ends[0].entry else {
            unreachable!()
        };
        let response = HostResponseSecretRevealed::from_value(
            end.response.as_ref().expect("reveal response").value(),
        )?;
        assert_eq!(
            response.result,
            Ok(if has_end {
                AgentSecretRevision::INITIAL
            } else {
                secret.revision
            })
        );
        assert!(!serde_json::to_string(&history)?.contains("snapshot-secret-value"));
        OplogShape::of(&history).assert_settled();
    }
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_pending_cache_set_admission_yields_and_replays_exact_bytes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for bytes in [vec![0u8, 255, 17, 128, 3], vec![]] {
        let faults = KeyValueStorageFaults::default();
        let wrapped = faults.clone();
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_key_value_storage: Some(Arc::new(move |inner| {
                    Arc::new(FaultInjectingKeyValueStorage::new(inner, wrapped.clone()))
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        let bucket = "__golem_wasi_keyvalue_cache".to_string();
        executor
            .invoke_and_await_typed::<()>(
                &component,
                &agent,
                "kv_prepare",
                data_value!(bucket.clone(), "untouched".to_string(), vec![91u8, 8]),
            )
            .await?;
        let before = faults.entity_calls("set", "custom");
        let release: PromiseId = executor
            .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
            .await?;
        let sibling_key = IdempotencyKey::fresh();
        let sibling_args = data_value!(release.clone());
        let mut output = executor.make_worker_log_event_stream(&worker).await?;
        let (promise_entered, promise_release) = executor.gate_next_oplog_function_end(
            &worker.agent_id,
            HostFunctionName::GolemApiGetPromiseResult,
            false,
        );
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                &sibling_key,
                "cache_sibling",
                sibling_args.clone(),
            )
            .await?;
        executor
            .complete_promise(&component.environment_id, &release, vec![])
            .await?;
        within(GATE_TIMEOUT, "sibling promise End receipt", promise_entered).await??;
        let mut gate = executor
            .gate_after_next_append(&worker.agent_id, |entry| {
                matches!(
                    entry,
                    OplogEntry::Start {
                        function_name: HostFunctionName::P3KeyvalueCacheSet,
                        ..
                    }
                )
            })
            .await;
        let key = IdempotencyKey::fresh();
        let args = data_value!(
            "set-admission-key".to_string(),
            bytes.clone(),
            Some(73001u32)
        );
        executor
            .invoke_agent_with_key(&component, &agent, &key, "cache_set", args.clone())
            .await?;
        within(GATE_TIMEOUT, "cache set admission Start", gate.entered()).await?;
        assert_eq!(faults.entity_calls("set", "custom"), before);
        let _ = promise_release.send(());
        let progress = output
            .wait_for_stdout("cache sibling added seven\n", GATE_TIMEOUT)
            .await;
        assert_eq!(faults.entity_calls("set", "custom"), before);
        drop(gate);
        progress?;
        assert_eq!(
            executor
                .invoke_and_await_typed_with_key::<u64>(
                    &component,
                    &agent,
                    &sibling_key,
                    "cache_sibling",
                    sibling_args,
                )
                .await?,
            7
        );
        let result: Result<(), String> = executor
            .invoke_and_await_typed_with_key(&component, &agent, &key, "cache_set", args.clone())
            .await?;
        assert_eq!(result, Ok(()));
        assert_eq!(faults.entity_calls("set", "custom"), before + 1);
        let executor = executor.restart(Teardown::Drop).await?;
        assert_eq!(
            executor
                .invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!())
                .await?,
            7
        );
        let result: Result<(), String> = executor
            .invoke_and_await_typed_with_key(&component, &agent, &key, "cache_set", args)
            .await?;
        assert_eq!(result, Ok(()));
        assert_eq!(faults.entity_calls("set", "custom"), before + 1);
        for (key, expected) in [
            ("set-admission-key", bytes.clone()),
            ("untouched", vec![91u8, 8]),
        ] {
            let value: Result<Option<Vec<u8>>, String> = executor
                .invoke_and_await_typed(
                    &component,
                    &agent,
                    "kv_get",
                    data_value!(bucket.clone(), key.to_string()),
                )
                .await?;
            assert_eq!(value, Ok(Some(expected)));
        }
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let operations = history.starts_of("keyvalue::cache::set");
        assert_eq!(operations.len(), 1);
        let PublicOplogEntry::Start(operation) = &operations[0].entry else {
            unreachable!()
        };
        let request = HostRequestKVCacheKeyValueAndTtl::from_value(
            operation
                .request
                .as_ref()
                .expect("cache set request")
                .value(),
        )?;
        assert_eq!(request.key, "set-admission-key");
        assert_eq!(request.length, bytes.len());
        assert_eq!(request.ttl_ms, Some(73001));
        let admissions = history.starts_of("keyvalue::cache::set-admission");
        assert_eq!(admissions.len(), 1);
        let PublicOplogEntry::Start(admitted) = &admissions[0].entry else {
            unreachable!()
        };
        assert_eq!(admitted.invocation_id, operation.invocation_id);
        assert_eq!(admitted.request, operation.request);
        assert_eq!(
            operation
                .invocation_id
                .expect("cache set attribution")
                .anchor,
            history.method_starts("cache_set")[0].oplog_index
        );
        for index in [operations[0].oplog_index, admissions[0].oplog_index] {
            let call = history.call(index);
            assert_eq!(call.ends.len(), 1);
            assert_eq!(call.deliveries.len(), 1);
            assert!(call.cancellations.is_empty());
            assert!(call.discards.is_empty());
        }
        OplogShape::of(&history).assert_settled();
    }
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_pending_cache_delete_admission_yields_and_replays_without_redeleting(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for initial in [Some(vec![0u8, 255, 17, 128, 3]), Some(vec![]), None] {
        let faults = KeyValueStorageFaults::default();
        let wrapped = faults.clone();
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_key_value_storage: Some(Arc::new(move |inner| {
                    Arc::new(FaultInjectingKeyValueStorage::new(inner, wrapped.clone()))
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        let bucket = "__golem_wasi_keyvalue_cache".to_string();
        for (key, bytes) in [
            ("untouched", Some(vec![91u8, 8])),
            ("delete-admission-key", initial),
        ] {
            if let Some(bytes) = bytes {
                executor
                    .invoke_and_await_typed::<()>(
                        &component,
                        &agent,
                        "kv_prepare",
                        data_value!(bucket.clone(), key.to_string(), bytes),
                    )
                    .await?;
            }
        }
        let before = faults.calls("delete");
        let release: PromiseId = executor
            .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
            .await?;
        let sibling_key = IdempotencyKey::fresh();
        let sibling_args = data_value!(release.clone());
        let mut output = executor.make_worker_log_event_stream(&worker).await?;
        let (promise_entered, promise_release) = executor.gate_next_oplog_function_end(
            &worker.agent_id,
            HostFunctionName::GolemApiGetPromiseResult,
            false,
        );
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                &sibling_key,
                "cache_sibling",
                sibling_args.clone(),
            )
            .await?;
        executor
            .complete_promise(&component.environment_id, &release, vec![])
            .await?;
        within(GATE_TIMEOUT, "sibling promise End receipt", promise_entered).await??;
        let mut gate = executor
            .gate_after_next_append(&worker.agent_id, |entry| {
                matches!(
                    entry,
                    OplogEntry::Start {
                        function_name: HostFunctionName::P3KeyvalueCacheDelete,
                        ..
                    }
                )
            })
            .await;
        let key = IdempotencyKey::fresh();
        let args = data_value!("delete-admission-key".to_string());
        executor
            .invoke_agent_with_key(&component, &agent, &key, "cache_delete", args.clone())
            .await?;
        within(GATE_TIMEOUT, "cache delete admission Start", gate.entered()).await?;
        assert_eq!(faults.calls("delete"), before);
        let _ = promise_release.send(());
        let progress = output
            .wait_for_stdout("cache sibling added seven\n", GATE_TIMEOUT)
            .await;
        assert_eq!(faults.calls("delete"), before);
        drop(gate);
        progress?;
        assert_eq!(
            executor
                .invoke_and_await_typed_with_key::<u64>(
                    &component,
                    &agent,
                    &sibling_key,
                    "cache_sibling",
                    sibling_args,
                )
                .await?,
            7
        );
        let result: Result<(), String> = executor
            .invoke_and_await_typed_with_key(&component, &agent, &key, "cache_delete", args.clone())
            .await?;
        assert_eq!(result, Ok(()));
        assert_eq!(faults.calls("delete"), before + 1);
        let executor = executor.restart(Teardown::Drop).await?;
        assert_eq!(
            executor
                .invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!(),)
                .await?,
            7
        );
        let result: Result<(), String> = executor
            .invoke_and_await_typed_with_key(&component, &agent, &key, "cache_delete", args)
            .await?;
        assert_eq!(result, Ok(()));
        assert_eq!(faults.calls("delete"), before + 1);
        for (key, expected) in [
            ("delete-admission-key", None),
            ("untouched", Some(vec![91u8, 8])),
        ] {
            let value: Result<Option<Vec<u8>>, String> = executor
                .invoke_and_await_typed(
                    &component,
                    &agent,
                    "kv_get",
                    data_value!(bucket.clone(), key.to_string()),
                )
                .await?;
            assert_eq!(value, Ok(expected));
        }
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let operations = history.starts_of("keyvalue::cache::delete");
        let admissions = history.starts_of("keyvalue::cache::delete-admission");
        assert_eq!(operations.len(), 1);
        assert_eq!(admissions.len(), 1);
        let PublicOplogEntry::Start(operation) = &operations[0].entry else {
            unreachable!()
        };
        let PublicOplogEntry::Start(admission) = &admissions[0].entry else {
            unreachable!()
        };
        let request = HostRequestKVCacheKey::from_value(
            operation
                .request
                .as_ref()
                .expect("cache delete request")
                .value(),
        )?;
        assert_eq!(request.key, "delete-admission-key");
        assert_eq!(admission.invocation_id, operation.invocation_id);
        assert_eq!(admission.request, operation.request);
        assert_eq!(
            operation
                .invocation_id
                .expect("cache delete attribution")
                .anchor,
            history.method_starts("cache_delete")[0].oplog_index
        );
        for index in [operations[0].oplog_index, admissions[0].oplog_index] {
            let call = history.call(index);
            assert_eq!(call.ends.len(), 1);
            assert_eq!(call.deliveries.len(), 1);
            assert!(call.cancellations.is_empty());
            assert!(call.discards.is_empty());
        }
        OplogShape::of(&history).assert_settled();
    }
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_pending_cache_set_keeps_its_original_body_snapshot(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let faults = KeyValueStorageFaults::default();
    let wrapped = faults.clone();
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_key_value_storage: Some(Arc::new(move |inner| {
                Arc::new(FaultInjectingKeyValueStorage::new(inner, wrapped.clone()))
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, guest)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let mutate: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;
    let start: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;
    let mut output = executor.make_worker_log_event_stream(&worker).await?;
    let key = IdempotencyKey::fresh();
    let args = data_value!("snapshot-key".to_string(), mutate.clone(), start.clone());
    executor
        .invoke_agent_with_key(&component, &agent, &key, "cache_set_snapshot", args.clone())
        .await?;
    let mutation_start = poll_until(
        GATE_TIMEOUT,
        POLL_INTERVAL,
        "both snapshot promise Starts",
        || async {
            executor.commit_oplog(&worker.agent_id).await?;
            let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            let Some(method) = history.method_starts("cache_set_snapshot").first().copied() else {
                return Ok(Err("snapshot invocation has not started".to_string()));
            };
            let mut starts = history
                .starts_of("golem::api::get_promise_result")
                .into_iter()
                .filter_map(|entry| match &entry.entry {
                    PublicOplogEntry::Start(start) => start
                        .invocation_id
                        .filter(|id| id.anchor == method.oplog_index)
                        .map(|id| (id.ordinal, entry.oplog_index)),
                    _ => None,
                })
                .collect::<Vec<_>>();
            if starts.len() != 2 {
                return Ok(Err(format!(
                    "expected two promise Starts, found {}",
                    starts.len()
                )));
            }
            starts.sort_by_key(|(ordinal, _)| *ordinal);
            // The guest polls the mutation task first in join!.
            Ok(Ok(starts[0].1))
        },
    )
    .await?;
    let (mutation_entered, mutation_release) = executor.gate_oplog_function_end_at(
        &worker.agent_id,
        HostFunctionName::GolemApiGetPromiseResult,
        mutation_start,
        false,
    );
    executor
        .complete_promise(&component.environment_id, &mutate, vec![])
        .await?;
    within(
        GATE_TIMEOUT,
        "mutation promise End receipt",
        mutation_entered,
    )
    .await??;
    let mut gate = executor
        .gate_after_next_append(&worker.agent_id, |entry| {
            matches!(
                entry,
                OplogEntry::Start {
                    function_name: HostFunctionName::P3KeyvalueCacheSet,
                    ..
                }
            )
        })
        .await;
    let calls_before = faults.entity_calls("set", "custom");
    executor
        .complete_promise(&component.environment_id, &start, vec![])
        .await?;
    within(GATE_TIMEOUT, "snapshot cache set Start", gate.entered()).await?;
    let _ = mutation_release.send(());
    let progress = output
        .wait_for_stdout("cache set body extended\n", GATE_TIMEOUT)
        .await;
    assert_eq!(faults.entity_calls("set", "custom"), calls_before);
    drop(gate);
    progress?;
    let result: Result<(), String> = executor
        .invoke_and_await_typed_with_key(
            &component,
            &agent,
            &key,
            "cache_set_snapshot",
            args.clone(),
        )
        .await?;
    assert_eq!(result, Ok(()));
    assert_eq!(faults.entity_calls("set", "custom"), calls_before + 1);
    let executor = executor.restart(Teardown::Drop).await?;
    let result: Result<(), String> = executor
        .invoke_and_await_typed_with_key(&component, &agent, &key, "cache_set_snapshot", args)
        .await?;
    assert_eq!(result, Ok(()));
    assert_eq!(faults.entity_calls("set", "custom"), calls_before + 1);
    let bytes: Result<Option<Vec<u8>>, String> = executor
        .invoke_and_await_typed(
            &component,
            &agent,
            "kv_get",
            data_value!(
                "__golem_wasi_keyvalue_cache".to_string(),
                "snapshot-key".to_string()
            ),
        )
        .await?;
    assert_eq!(bytes, Ok(Some(vec![0u8, 255, 17, 128, 3])));
    executor
        .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let starts = history.starts_of("keyvalue::cache::set");
    assert_eq!(starts.len(), 1);
    let PublicOplogEntry::Start(operation) = &starts[0].entry else {
        unreachable!()
    };
    let request = HostRequestKVCacheKeyValueAndTtl::from_value(
        operation
            .request
            .as_ref()
            .expect("snapshot set request")
            .value(),
    )?;
    assert_eq!(request.key, "snapshot-key");
    assert_eq!(request.length, 5);
    assert_eq!(request.ttl_ms, Some(73001));
    OplogShape::of(&history).assert_settled();
    Ok(())
}

async fn a_persisted_cache_admission_recovers_before_resource_delivery(
    operation: &'static str,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    guest: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let method = if operation == "vacancy-fill" {
        "cache_fill_after_release".to_string()
    } else {
        format!("cache_{}", operation.replace('-', "_"))
    };
    let host_function = if operation == "vacancy-fill" {
        "keyvalue::cache::vacancy::vacancy-fill".to_string()
    } else {
        format!("keyvalue::cache::{operation}")
    };
    let admission_function = format!("{host_function}-admission");
    for before_operation_start in [true, false] {
        let faults = KeyValueStorageFaults::default();
        let wrapped = faults.clone();
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_key_value_storage: Some(Arc::new(move |inner| {
                    Arc::new(FaultInjectingKeyValueStorage::new(inner, wrapped.clone()))
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        let expected = vec![0u8, 255, 17, 128, 3];
        let fill_release: Option<PromiseId> = if operation == "vacancy-fill" {
            let release = executor
                .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
                .await?;
            executor
                .complete_promise(&component.environment_id, &release, vec![])
                .await?;
            Some(release)
        } else {
            executor
                .invoke_and_await_typed::<()>(
                    &component,
                    &agent,
                    "kv_prepare",
                    data_value!(
                        "__golem_wasi_keyvalue_cache".to_string(),
                        "persisted-admission".to_string(),
                        if operation == "set" {
                            vec![91u8, 8]
                        } else {
                            expected.clone()
                        }
                    ),
                )
                .await?;
            None
        };
        let calls = || match operation {
            "exists" => faults.calls("exists"),
            "delete" => faults.calls("delete"),
            "set" | "vacancy-fill" => faults.entity_calls("set", "custom"),
            _ => faults.entity_calls("get", "custom"),
        };
        let before = calls();
        let mut gate = if before_operation_start || operation == "vacancy-fill" {
            if operation == "vacancy-fill" {
                executor
                    .gate_after_next_append(&worker.agent_id, |entry| {
                        matches!(
                            entry,
                            OplogEntry::Start {
                                function_name:
                                    HostFunctionName::P3KeyvalueCacheVacancyFillAdmission,
                                ..
                            }
                        )
                    })
                    .await
            } else if operation == "delete" {
                executor
                    .gate_after_next_append(&worker.agent_id, |entry| {
                        matches!(
                            entry,
                            OplogEntry::Start {
                                function_name: HostFunctionName::P3KeyvalueCacheDeleteAdmission,
                                ..
                            }
                        )
                    })
                    .await
            } else if operation == "get-or-set" {
                executor
                    .gate_after_next_append(&worker.agent_id, |entry| {
                        matches!(
                            entry,
                            OplogEntry::Start {
                                function_name: HostFunctionName::P3KeyvalueCacheGetOrSetAdmission,
                                ..
                            }
                        )
                    })
                    .await
            } else if operation == "set" {
                executor
                    .gate_after_next_append(&worker.agent_id, |entry| {
                        matches!(
                            entry,
                            OplogEntry::Start {
                                function_name: HostFunctionName::P3KeyvalueCacheSetAdmission,
                                ..
                            }
                        )
                    })
                    .await
            } else if operation == "exists" {
                executor
                    .gate_after_next_append(&worker.agent_id, |entry| {
                        matches!(
                            entry,
                            OplogEntry::Start {
                                function_name: HostFunctionName::P3KeyvalueCacheExistsAdmission,
                                ..
                            }
                        )
                    })
                    .await
            } else {
                executor
                    .gate_after_next_append(&worker.agent_id, |entry| {
                        matches!(
                            entry,
                            OplogEntry::Start {
                                function_name: HostFunctionName::P3KeyvalueCacheGetAdmission,
                                ..
                            }
                        )
                    })
                    .await
            }
        } else {
            executor.gate_next_call_end(&worker.agent_id, true).await
        };
        let key = IdempotencyKey::fresh();
        let args = if let Some(release) = fill_release {
            data_value!("persisted-admission".to_string(), expected.clone(), release)
        } else if operation == "set" {
            data_value!(
                "persisted-admission".to_string(),
                expected.clone(),
                Some(73001u32)
            )
        } else {
            data_value!("persisted-admission".to_string())
        };
        executor
            .invoke_agent_with_key(&component, &agent, &key, &method, args.clone())
            .await?;
        if operation == "vacancy-fill" && !before_operation_start {
            within(
                GATE_TIMEOUT,
                "fill admission Start before arming End gate",
                gate.entered(),
            )
            .await?;
            let end_gate = executor.gate_next_call_end(&worker.agent_id, true).await;
            drop(gate);
            gate = end_gate;
        }
        within(GATE_TIMEOUT, "cache admission crash prefix", gate.entered()).await?;
        executor.commit_oplog(&worker.agent_id).await?;
        let prefix = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let admissions = prefix.starts_of(&admission_function);
        assert_eq!(admissions.len(), 1);
        let admission_index = admissions[0].oplog_index;
        if !before_operation_start {
            assert_eq!(gate.start_index(), admission_index);
        }
        let admission = prefix.call(admission_index);
        assert_eq!(admission.ends.len(), usize::from(!before_operation_start));
        assert!(admission.deliveries.is_empty());
        assert!(admission.discards.is_empty());
        let operations = prefix.starts_of(&host_function);
        assert_eq!(operations.len(), usize::from(!before_operation_start));
        let operation_index = operations.first().map(|entry| entry.oplog_index);
        if let Some(index) = operation_index {
            assert!(prefix.call(index).ends.is_empty());
        }
        assert_eq!(calls(), before);

        gate.abort();
        let executor = executor.restart(Teardown::Drop).await?;
        drop(gate);
        if matches!(operation, "set" | "delete" | "vacancy-fill") {
            let result: Result<(), String> = within(
                GATE_TIMEOUT,
                "cache mutation acquisition recovered from its persisted prefix",
                executor.invoke_and_await_typed_with_key(&component, &agent, &key, &method, args),
            )
            .await??;
            assert_eq!(result, Ok(()));
            let bytes: Result<Option<Vec<u8>>, String> = executor
                .invoke_and_await_typed(
                    &component,
                    &agent,
                    "kv_get",
                    data_value!(
                        "__golem_wasi_keyvalue_cache".to_string(),
                        "persisted-admission".to_string()
                    ),
                )
                .await?;
            assert_eq!(
                bytes,
                Ok(if operation == "delete" {
                    None
                } else {
                    Some(expected)
                })
            );
        } else if operation == "exists" {
            let result: Result<bool, String> = within(
                GATE_TIMEOUT,
                "cache exists acquisition recovered from its persisted prefix",
                executor.invoke_and_await_typed_with_key(&component, &agent, &key, &method, args),
            )
            .await??;
            assert_eq!(result, Ok(true));
        } else {
            let result: Result<Option<Vec<u8>>, String> = within(
                GATE_TIMEOUT,
                "cache acquisition recovered from its persisted prefix",
                executor.invoke_and_await_typed_with_key(&component, &agent, &key, &method, args),
            )
            .await??;
            assert_eq!(result, Ok(Some(expected)));
        }
        assert_eq!(calls(), before + 1);
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        assert_eq!(history.starts_of(&admission_function).len(), 1);
        let operations = history.starts_of(&host_function);
        assert_eq!(operations.len(), 1);
        let recovered_operation_index = operations[0].oplog_index;
        if let Some(index) = operation_index {
            assert_eq!(recovered_operation_index, index);
        }
        for index in [admission_index, recovered_operation_index] {
            let call = history.call(index);
            assert_eq!(call.ends.len(), 1);
            assert_eq!(
                call.deliveries.len(),
                usize::from(operation != "vacancy-fill" || index == admission_index)
            );
            assert!(call.cancellations.is_empty());
            assert!(call.discards.is_empty());
        }
        OplogShape::of(&history).assert_settled();
    }
    Ok(())
}

rust_guest_test!(
    a_persisted_cache_get_admission_recovers_before_resource_delivery,
    a_persisted_cache_admission_recovers_before_resource_delivery("get")
);
rust_guest_test!(
    a_persisted_cache_exists_admission_recovers_before_resource_delivery,
    a_persisted_cache_admission_recovers_before_resource_delivery("exists")
);
rust_guest_test!(
    a_persisted_cache_set_admission_recovers_before_resource_delivery,
    a_persisted_cache_admission_recovers_before_resource_delivery("set")
);
rust_guest_test!(
    a_persisted_cache_get_or_set_admission_recovers_before_resource_delivery,
    a_persisted_cache_admission_recovers_before_resource_delivery("get-or-set")
);
rust_guest_test!(
    a_persisted_cache_delete_admission_recovers_before_resource_delivery,
    a_persisted_cache_admission_recovers_before_resource_delivery("delete")
);
rust_guest_test!(
    a_persisted_cache_vacancy_fill_admission_recovers_before_resource_delivery,
    a_persisted_cache_admission_recovers_before_resource_delivery("vacancy-fill")
);

async fn dropping_cache_calls_at_each_stage_cancels_without_delivering(
    operation: &'static str,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    guest: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let method = format!("drop_cache_{}", operation.replace('-', "_"));
    let host_function = if operation == "vacancy-fill" {
        "keyvalue::cache::vacancy::vacancy-fill".to_string()
    } else {
        format!("keyvalue::cache::{operation}")
    };
    let admission_function = format!("{host_function}-admission");
    for phase in ["unused", "getter", "admission", "publication"] {
        let cancelling_acquisition = matches!(phase, "admission" | "publication");
        if operation == "vacancy-fill" && !cancelling_acquisition {
            continue;
        }
        let faults = KeyValueStorageFaults::default();
        let wrapped = faults.clone();
        let calls = || match operation {
            "exists" => faults.calls("exists"),
            "delete" => faults.calls("delete"),
            "set" | "vacancy-fill" => faults.entity_calls("set", "custom"),
            _ => faults.entity_calls("get", "custom"),
        };
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_key_value_storage: Some(Arc::new(move |inner| {
                    Arc::new(FaultInjectingKeyValueStorage::new(inner, wrapped.clone()))
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        if matches!(operation, "set" | "delete") {
            executor
                .invoke_and_await_typed::<()>(
                    &component,
                    &agent,
                    "kv_prepare",
                    data_value!(
                        "__golem_wasi_keyvalue_cache".to_string(),
                        "cancel-cache-key".to_string(),
                        vec![91u8, 8]
                    ),
                )
                .await?;
        }
        let calls_before = calls();
        let cancel: PromiseId = executor
            .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
            .await?;
        let start: Option<PromiseId> = if cancelling_acquisition {
            Some(
                executor
                    .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
                    .await?,
            )
        } else {
            None
        };
        let mut admission = if phase == "admission" {
            if operation == "vacancy-fill" {
                Some(
                    executor
                        .gate_after_next_append(&worker.agent_id, |entry| {
                            matches!(
                                entry,
                                OplogEntry::Start {
                                    function_name: HostFunctionName::P3KeyvalueCacheVacancyFill,
                                    ..
                                }
                            )
                        })
                        .await,
                )
            } else if operation == "delete" {
                Some(
                    executor
                        .gate_after_next_append(&worker.agent_id, |entry| {
                            matches!(
                                entry,
                                OplogEntry::Start {
                                    function_name: HostFunctionName::P3KeyvalueCacheDelete,
                                    ..
                                }
                            )
                        })
                        .await,
                )
            } else if operation == "get-or-set" {
                Some(
                    executor
                        .gate_after_next_append(&worker.agent_id, |entry| {
                            matches!(
                                entry,
                                OplogEntry::Start {
                                    function_name: HostFunctionName::P3KeyvalueCacheGetOrSet,
                                    ..
                                }
                            )
                        })
                        .await,
                )
            } else if operation == "set" {
                Some(
                    executor
                        .gate_after_next_append(&worker.agent_id, |entry| {
                            matches!(
                                entry,
                                OplogEntry::Start {
                                    function_name: HostFunctionName::P3KeyvalueCacheSet,
                                    ..
                                }
                            )
                        })
                        .await,
                )
            } else if operation == "exists" {
                Some(
                    executor
                        .gate_after_next_append(&worker.agent_id, |entry| {
                            matches!(
                                entry,
                                OplogEntry::Start {
                                    function_name: HostFunctionName::P3KeyvalueCacheExists,
                                    ..
                                }
                            )
                        })
                        .await,
                )
            } else {
                Some(
                    executor
                        .gate_after_next_append(&worker.agent_id, |entry| {
                            matches!(
                                entry,
                                OplogEntry::Start {
                                    function_name: HostFunctionName::P3KeyvalueCacheGet,
                                    ..
                                }
                            )
                        })
                        .await,
                )
            }
        } else {
            None
        };
        let provider = (phase == "getter").then(|| {
            faults.gate_next_pass(if operation == "get-or-set" {
                "get"
            } else {
                operation
            })
        });
        let mut output = executor.make_worker_log_event_stream(&worker).await?;
        let key = IdempotencyKey::fresh();
        let args = if operation == "vacancy-fill" {
            data_value!(
                "cancel-cache-key".to_string(),
                phase.to_string(),
                cancel.clone(),
                start.clone(),
                None::<PromiseId>
            )
        } else {
            data_value!(
                "cancel-cache-key".to_string(),
                phase.to_string(),
                cancel.clone(),
                start.clone()
            )
        };
        executor
            .invoke_agent_with_key(&component, &agent, &key, &method, args.clone())
            .await?;
        let cancel_receipt = if cancelling_acquisition {
            let cancel_start = poll_until(
                GATE_TIMEOUT,
                POLL_INTERVAL,
                "both cache cancellation promise Starts",
                || async {
                    executor.commit_oplog(&worker.agent_id).await?;
                    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                    let Some(method) = history.method_starts(&method).first().copied() else {
                        return Ok(Err(
                            "cache cancellation invocation has not started".to_string()
                        ));
                    };
                    let mut calls = history
                        .starts_of("golem::api::get_promise_result")
                        .into_iter()
                        .filter_map(|entry| match &entry.entry {
                            PublicOplogEntry::Start(start) => start
                                .invocation_id
                                .filter(|id| id.anchor == method.oplog_index)
                                .map(|id| (id.ordinal, entry.oplog_index)),
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    if calls.len() != 2 {
                        return Ok(Err(format!(
                            "expected two promise Starts, found {}",
                            calls.len()
                        )));
                    }
                    // The guest polls cancellation first. Import ordinals are reserved before
                    // awaiting; append receipts of these two getters can arrive in either order.
                    calls.sort_by_key(|(ordinal, _)| *ordinal);
                    assert_ne!(calls[0].0, calls[1].0);
                    Ok(Ok(calls[0].1))
                },
            )
            .await?;
            Some(executor.gate_oplog_function_end_at(
                &worker.agent_id,
                HostFunctionName::GolemApiGetPromiseResult,
                cancel_start,
                false,
            ))
        } else {
            None
        };
        let mut publication = None;
        let cancel_release = if let Some((entered, release)) = cancel_receipt {
            executor
                .complete_promise(&component.environment_id, &cancel, vec![])
                .await?;
            within(GATE_TIMEOUT, "cancellation promise End receipt", entered).await??;
            if phase == "publication" {
                publication = Some(executor.gate_next_oplog_function_end(
                    &worker.agent_id,
                    if operation == "vacancy-fill" {
                        HostFunctionName::P3KeyvalueCacheVacancyFillAdmission
                    } else if operation == "delete" {
                        HostFunctionName::P3KeyvalueCacheDeleteAdmission
                    } else if operation == "get-or-set" {
                        HostFunctionName::P3KeyvalueCacheGetOrSetAdmission
                    } else if operation == "set" {
                        HostFunctionName::P3KeyvalueCacheSetAdmission
                    } else if operation == "exists" {
                        HostFunctionName::P3KeyvalueCacheExistsAdmission
                    } else {
                        HostFunctionName::P3KeyvalueCacheGetAdmission
                    },
                    false,
                ));
            }
            executor
                .complete_promise(
                    &component.environment_id,
                    start.as_ref().expect("admission start promise"),
                    vec![],
                )
                .await?;
            Some(release)
        } else {
            None
        };
        if let Some(admission) = admission.as_mut() {
            within(
                GATE_TIMEOUT,
                "abandoned cache admission",
                admission.entered(),
            )
            .await?;
            assert_eq!(calls(), calls_before);
        }
        let publication_release = if let Some((entered, release)) = publication {
            within(GATE_TIMEOUT, "cache admission End receipt", entered).await??;
            Some(release)
        } else {
            None
        };
        if let Some(provider) = &provider {
            within(GATE_TIMEOUT, "cache getter provider", provider.entered()).await?;
        }
        if phase == "unused" {
            output
                .wait_for_stdout(
                    &format!("cache {operation} resource acquired without getter\n"),
                    GATE_TIMEOUT,
                )
                .await?;
            assert_eq!(calls(), calls_before);
        }
        if let Some(release) = cancel_release {
            let _ = release.send(());
            let progress = output
                .wait_for_stdout("cache acquisition dropped\n", GATE_TIMEOUT)
                .await;
            assert_eq!(calls(), calls_before);
            drop(admission.take());
            drop(publication_release);
            progress?;
        } else {
            executor
                .complete_promise(&component.environment_id, &cancel, vec![])
                .await?;
        }
        assert!(
            !within(
                GATE_TIMEOUT,
                "dropped cache acquisition or resource",
                executor.invoke_and_await_typed_with_key::<bool>(
                    &component, &agent, &key, &method, args
                )
            )
            .await??
        );
        assert_eq!(
            within(
                GATE_TIMEOUT,
                "sibling after cache cancellation",
                executor.invoke_and_await_typed::<u64>(
                    &component,
                    &agent,
                    "add_when_released",
                    data_value!(Option::<PromiseId>::None, 7u64)
                )
            )
            .await??,
            7
        );
        drop(admission);
        if let Some(provider) = &provider {
            within(
                GATE_TIMEOUT,
                "cache getter provider disposal",
                provider.exited(),
            )
            .await?;
        }
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let attempts = usize::from(phase == "getter");
        assert_eq!(calls(), calls_before + attempts);
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let starts = history.starts_of(&host_function);
        assert_eq!(starts.len(), 1);
        let call = history.call(starts[0].oplog_index);
        assert_eq!(call.cancellations.len(), 1);
        assert!(call.ends.is_empty());
        assert!(call.deliveries.is_empty());
        let admissions = history.starts_of(&admission_function);
        assert_eq!(admissions.len(), 1);
        let admission = history.call(admissions[0].oplog_index);
        assert_eq!(
            admission.cancellations.len(),
            usize::from(phase == "admission")
        );
        assert_eq!(admission.ends.len(), usize::from(phase != "admission"));
        assert_eq!(
            admission.deliveries.len(),
            usize::from(!cancelling_acquisition)
        );
        assert_eq!(
            admission.discards.len(),
            usize::from(phase == "publication")
        );
        OplogShape::of(&history).assert_settled();
        let executor = executor.restart(Teardown::Drop).await?;
        assert_eq!(
            executor
                .invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!())
                .await?,
            7
        );
        assert_eq!(calls(), calls_before + attempts);
        if matches!(operation, "set" | "delete" | "vacancy-fill") {
            let bytes: Result<Option<Vec<u8>>, String> = executor
                .invoke_and_await_typed(
                    &component,
                    &agent,
                    "kv_get",
                    data_value!(
                        "__golem_wasi_keyvalue_cache".to_string(),
                        "cancel-cache-key".to_string()
                    ),
                )
                .await?;
            assert_eq!(
                bytes,
                Ok(if operation == "vacancy-fill" {
                    None
                } else {
                    Some(vec![91u8, 8])
                })
            );
        }
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        OplogShape::of(&executor.get_oplog(&worker, OplogIndex::INITIAL).await?).assert_settled();
    }
    Ok(())
}

rust_guest_test!(
    dropping_cache_get_at_each_stage_cancels_without_delivering,
    dropping_cache_calls_at_each_stage_cancels_without_delivering("get")
);
rust_guest_test!(
    dropping_cache_exists_at_each_stage_cancels_without_delivering,
    dropping_cache_calls_at_each_stage_cancels_without_delivering("exists")
);
rust_guest_test!(
    dropping_cache_set_at_each_stage_cancels_without_delivering,
    dropping_cache_calls_at_each_stage_cancels_without_delivering("set")
);
rust_guest_test!(
    dropping_cache_get_or_set_at_each_stage_cancels_without_delivering,
    dropping_cache_calls_at_each_stage_cancels_without_delivering("get-or-set")
);
rust_guest_test!(
    dropping_cache_delete_at_each_stage_cancels_without_delivering,
    dropping_cache_calls_at_each_stage_cancels_without_delivering("delete")
);
rust_guest_test!(
    dropping_a_cache_vacancy_fill_during_acquisition_cancels_without_delivering,
    dropping_cache_calls_at_each_stage_cancels_without_delivering("vacancy-fill")
);

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_pending_keyvalue_get_many_yields_and_replays_positional_values(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (empty, fail_first) in [(false, false), (true, false), (false, true)] {
        let faults = KeyValueStorageFaults::default();
        let wrapped = faults.clone();
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_key_value_storage: Some(Arc::new(move |inner| {
                    Arc::new(FaultInjectingKeyValueStorage::new(inner, wrapped.clone()))
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        for (key, bytes) in [
            ("present-a", vec![0u8, 255, 17]),
            ("empty", vec![]),
            ("present-b", vec![128u8, 3]),
        ] {
            executor
                .invoke_and_await_typed::<()>(
                    &component,
                    &agent,
                    "kv_prepare",
                    data_value!("batch-store".to_string(), key.to_string(), bytes),
                )
                .await?;
        }
        let keys = if empty {
            Vec::new()
        } else {
            ["present-a", "missing", "empty", "present-b", "present-a"]
                .map(str::to_string)
                .to_vec()
        };
        let expected = if empty {
            vec![]
        } else {
            vec![
                Some(vec![0u8, 255, 17]),
                None,
                Some(vec![]),
                Some(vec![128u8, 3]),
                Some(vec![0u8, 255, 17]),
            ]
        };
        let before = faults.entity_calls("get_many", "custom");
        let gate = if fail_first {
            faults.gate_next(
                "get_many",
                KeyValueStorageError::other("transient batch read"),
            )
        } else {
            faults.gate_next_pass("get_many")
        };
        let key = IdempotencyKey::fresh();
        let args = data_value!("batch-store".to_string(), keys.clone());
        executor
            .invoke_agent_with_key(&component, &agent, &key, "kv_get_many", args.clone())
            .await?;
        within(GATE_TIMEOUT, "batch read provider entry", gate.entered()).await?;
        let sibling = within(
            GATE_TIMEOUT,
            "sibling progress while batch read is held",
            executor.invoke_and_await_typed::<u64>(
                &component,
                &agent,
                "add_when_released",
                data_value!(Option::<PromiseId>::None, 7u64),
            ),
        )
        .await;
        gate.release();
        assert_eq!(sibling??, 7);
        let result: Result<Vec<Option<Vec<u8>>>, String> = executor
            .invoke_and_await_typed_with_key(&component, &agent, &key, "kv_get_many", args.clone())
            .await?;
        assert_eq!(result, Ok(expected.clone()));
        let attempts = before + if fail_first { 2 } else { 1 };
        assert_eq!(faults.entity_calls("get_many", "custom"), attempts);
        let executor = executor.restart(Teardown::Drop).await?;
        assert_eq!(
            executor
                .invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!())
                .await?,
            7
        );
        let result: Result<Vec<Option<Vec<u8>>>, String> = executor
            .invoke_and_await_typed_with_key(&component, &agent, &key, "kv_get_many", args)
            .await?;
        assert_eq!(result, Ok(expected));
        assert_eq!(faults.entity_calls("get_many", "custom"), attempts);
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let starts = history.starts_of("keyvalue::eventual_batch::get_many");
        assert_eq!(starts.len(), 1);
        let PublicOplogEntry::Start(start) = &starts[0].entry else {
            unreachable!()
        };
        let request = HostRequestKVBucketAndKeys::from_value(
            start.request.as_ref().expect("batch request").value(),
        )?;
        assert_eq!(request.bucket, "batch-store");
        assert_eq!(request.keys, keys);
        assert_eq!(
            start.invocation_id.expect("batch read attribution").anchor,
            history.method_starts("kv_get_many")[0].oplog_index
        );
        let call = history.call(starts[0].oplog_index);
        assert_eq!(call.ends.len(), 1);
        assert_eq!(call.deliveries.len(), 1);
        assert!(call.cancellations.is_empty());
        OplogShape::of(&history).assert_settled();
    }
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_pending_keyvalue_get_yields_to_a_sibling_and_replays_exact_bytes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (stored, fail_first) in [
        (Some(vec![0u8, 255, 17, 3, 128]), false),
        (None, false),
        (Some(vec![]), false),
        (Some(vec![7u8, 1, 254]), true),
    ] {
        let faults = KeyValueStorageFaults::default();
        let wrapped = faults.clone();
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_key_value_storage: Some(Arc::new(move |inner| {
                    Arc::new(FaultInjectingKeyValueStorage::new(inner, wrapped.clone()))
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        if let Some(bytes) = stored.clone() {
            executor
                .invoke_and_await_typed::<()>(
                    &component,
                    &agent,
                    "kv_prepare",
                    data_value!("read-store".to_string(), "read-key".to_string(), bytes),
                )
                .await?;
        }
        let before = faults.entity_calls("get", "custom");
        let gate = if fail_first {
            faults.gate_next("get", KeyValueStorageError::other("transient get failure"))
        } else {
            faults.gate_next_pass("get")
        };
        let key = IdempotencyKey::fresh();
        let args = data_value!("read-store".to_string(), "read-key".to_string());
        executor
            .invoke_agent_with_key(&component, &agent, &key, "kv_get", args.clone())
            .await?;
        within(GATE_TIMEOUT, "keyvalue get provider entry", gate.entered()).await?;
        assert_eq!(faults.entity_calls("get", "custom"), before + 1);
        let sibling = within(
            GATE_TIMEOUT,
            "sibling progress while keyvalue get is held",
            executor.invoke_and_await_typed::<u64>(
                &component,
                &agent,
                "add_when_released",
                data_value!(Option::<PromiseId>::None, 7u64),
            ),
        )
        .await;
        gate.release();
        assert_eq!(sibling??, 7);
        let result: Result<Option<Vec<u8>>, String> = executor
            .invoke_and_await_typed_with_key(&component, &agent, &key, "kv_get", args.clone())
            .await?;
        assert_eq!(result, Ok(stored.clone()));
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let attempts = before + if fail_first { 2 } else { 1 };
        assert_eq!(faults.entity_calls("get", "custom"), attempts);
        let executor = executor.restart(Teardown::Drop).await?;
        assert_eq!(
            executor
                .invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!())
                .await?,
            7
        );
        let replayed: Result<Option<Vec<u8>>, String> = executor
            .invoke_and_await_typed_with_key(&component, &agent, &key, "kv_get", args)
            .await?;
        assert_eq!(replayed, Ok(stored));
        assert_eq!(
            faults.entity_calls("get", "custom"),
            attempts,
            "completed replay must not enter storage"
        );
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let starts = history.starts_of("keyvalue::eventual::get");
        assert_eq!(starts.len(), 1);
        let invocations = history.method_starts("kv_get");
        assert_eq!(invocations.len(), 1);
        let PublicOplogEntry::Start(start) = &starts[0].entry else {
            unreachable!()
        };
        assert_eq!(
            start.invocation_id.expect("get attribution").anchor,
            invocations[0].oplog_index
        );
        let call = history.call(starts[0].oplog_index);
        assert_eq!(call.ends.len(), 1);
        assert_eq!(call.deliveries.len(), 1);
        assert!(call.cancellations.is_empty());
        OplogShape::of(&history).assert_settled();
    }
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_pending_keyvalue_exists_yields_to_a_sibling_and_replays_without_storage(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (present, fail_first) in [(true, false), (false, false), (true, true)] {
        let faults = KeyValueStorageFaults::default();
        let wrapped_faults = faults.clone();
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_key_value_storage: Some(Arc::new(move |inner| {
                    Arc::new(FaultInjectingKeyValueStorage::new(
                        inner,
                        wrapped_faults.clone(),
                    ))
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        if present {
            executor
                .invoke_and_await_typed::<()>(
                    &component,
                    &agent,
                    "kv_prepare",
                    data_value!(
                        "probe-store".to_string(),
                        "probe-key".to_string(),
                        b"present".to_vec()
                    ),
                )
                .await?;
        }
        // Only the user key-value service uses this label on KeyValueStorage.
        let before = faults.calls("exists");
        let gate = if fail_first {
            faults.gate_next(
                "exists",
                KeyValueStorageError::other("transient exists failure"),
            )
        } else {
            faults.gate_next_pass("exists")
        };
        let key = IdempotencyKey::fresh();
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                &key,
                "kv_exists",
                data_value!("probe-store".to_string(), "probe-key".to_string()),
            )
            .await?;
        within(GATE_TIMEOUT, "keyvalue provider entry", gate.entered()).await?;
        let sibling = within(
            GATE_TIMEOUT,
            "sibling progress while keyvalue exists is held",
            executor.invoke_and_await_typed::<u64>(
                &component,
                &agent,
                "add_when_released",
                data_value!(Option::<PromiseId>::None, 7u64),
            ),
        )
        .await;
        gate.release();
        assert_eq!(sibling??, 7);
        let response: Result<bool, String> = executor
            .invoke_and_await_typed_with_key(
                &component,
                &agent,
                &key,
                "kv_exists",
                data_value!("probe-store".to_string(), "probe-key".to_string()),
            )
            .await?;
        assert_eq!(response, Ok(present));
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let attempts = before + if fail_first { 2 } else { 1 };
        assert_eq!(faults.calls("exists"), attempts);
        let executor = executor.restart(Teardown::Drop).await?;
        assert_eq!(
            executor
                .invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!())
                .await?,
            7
        );
        assert_eq!(
            faults.calls("exists"),
            attempts,
            "completed replay must not enter storage"
        );
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let starts = history.starts_of("keyvalue::eventual::exists");
        assert_eq!(starts.len(), 1);
        let invocations = history.method_starts("kv_exists");
        assert_eq!(invocations.len(), 1);
        let PublicOplogEntry::Start(start) = &starts[0].entry else {
            unreachable!()
        };
        assert_eq!(
            start.invocation_id.expect("exists attribution").anchor,
            invocations[0].oplog_index
        );
        let call = history.call(starts[0].oplog_index);
        assert_eq!(call.ends.len(), 1);
        assert_eq!(call.deliveries.len(), 1);
        assert!(call.cancellations.is_empty());
        OplogShape::of(&history).assert_settled();
    }
    Ok(())
}

async fn cancelling_a_keyvalue_read_disposes_the_provider_or_retry_wait(
    operation: &'static str,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    guest: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let method = format!("drop_pending_kv_{operation}");
    let host_function = if matches!(operation, "get_many" | "get_keys") {
        format!("keyvalue::eventual_batch::{operation}")
    } else {
        format!("keyvalue::eventual::{operation}")
    };
    for during_backoff in [false, true] {
        let faults = KeyValueStorageFaults::default();
        let wrapped = faults.clone();
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_key_value_storage: Some(Arc::new(move |inner| {
                    Arc::new(FaultInjectingKeyValueStorage::new(inner, wrapped.clone()))
                })),
                configure: Some(Arc::new(|config| {
                    config.retry.min_delay = PARKED_RETRY_DELAY;
                    config.retry.max_delay = PARKED_RETRY_DELAY;
                    config.retry.max_jitter_factor = None;
                    config.max_in_function_retry_delay = PARKED_RETRY_DELAY;
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        let cancel: PromiseId = executor
            .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
            .await?;
        let gate = if during_backoff {
            faults.gate_next(operation, KeyValueStorageError::other("retry read"))
        } else {
            faults.gate_next_pass(operation)
        };
        let key = IdempotencyKey::fresh();
        let args = if operation == "get_keys" {
            data_value!("cancel-store".to_string(), cancel.clone())
        } else if operation == "get_many" {
            data_value!(
                "cancel-store".to_string(),
                vec![
                    "cancel-key".to_string(),
                    "missing".to_string(),
                    "cancel-key".to_string()
                ],
                cancel.clone()
            )
        } else {
            data_value!(
                "cancel-store".to_string(),
                "cancel-key".to_string(),
                cancel.clone()
            )
        };
        executor
            .invoke_agent_with_key(&component, &agent, &key, &method, args.clone())
            .await?;
        within(
            GATE_TIMEOUT,
            "cancellable exists provider entry",
            gate.entered(),
        )
        .await?;
        if during_backoff {
            gate.release();
            poll_until(GATE_TIMEOUT, POLL_INTERVAL, "exists contextual retry backoff", || async {
            let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            Ok(if history.iter().any(|entry| matches!(&entry.entry, PublicOplogEntry::Error(error) if error.retrying_start_index.is_some())) { Ok(()) } else { Err("retry is not recorded".to_string()) })
        }).await?;
        }
        assert_eq!(
            executor
                .invoke_and_await_typed::<u64>(
                    &component,
                    &agent,
                    "add_when_released",
                    data_value!(Option::<PromiseId>::None, 7u64)
                )
                .await?,
            7
        );
        executor
            .complete_promise(&component.environment_id, &cancel, vec![])
            .await?;
        assert!(
            !within(
                GATE_TIMEOUT,
                "guest cancellation of exists",
                executor.invoke_and_await_typed_with_key::<bool>(
                    &component, &agent, &key, &method, args
                )
            )
            .await??
        );
        // In the provider case no release was sent: exit proves disposal, not completion.
        within(GATE_TIMEOUT, "exists provider disposal", gate.exited()).await?;
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let starts = entries.starts_of(&host_function);
        assert_eq!(starts.len(), 1);
        let call = entries.call(starts[0].oplog_index);
        assert_eq!(call.cancellations.len(), 1);
        assert!(call.ends.is_empty());
        assert!(call.deliveries.is_empty());
        OplogShape::of(&entries).assert_settled();
        let executor = executor.restart(Teardown::Drop).await?;
        assert_eq!(
            executor
                .invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!())
                .await?,
            7
        );
        assert_eq!(
            if matches!(operation, "exists" | "get_keys") {
                faults.calls(operation)
            } else {
                faults.entity_calls(operation, "custom")
            },
            1,
            "cancelled replay must not enter storage"
        );
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        OplogShape::of(&executor.get_oplog(&worker, OplogIndex::INITIAL).await?).assert_settled();
    }
    Ok(())
}

rust_guest_test!(
    cancelling_keyvalue_exists_disposes_the_provider_or_retry_wait,
    cancelling_a_keyvalue_read_disposes_the_provider_or_retry_wait("exists")
);
rust_guest_test!(
    cancelling_keyvalue_get_disposes_the_provider_or_retry_wait,
    cancelling_a_keyvalue_read_disposes_the_provider_or_retry_wait("get")
);
rust_guest_test!(
    cancelling_keyvalue_get_many_disposes_the_provider_or_retry_wait,
    cancelling_a_keyvalue_read_disposes_the_provider_or_retry_wait("get_many")
);
rust_guest_test!(
    cancelling_keyvalue_get_keys_disposes_the_provider_or_retry_wait,
    cancelling_a_keyvalue_read_disposes_the_provider_or_retry_wait("get_keys")
);

async fn incomplete_keyvalue_calls_repair_the_original_start(
    operation: &'static str,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    guest: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let cache_operation = operation.strip_prefix("cache_");
    let method = if cache_operation.is_some() {
        operation.to_string()
    } else {
        format!("kv_{operation}")
    };
    let provider_operation = if operation == "cache_get_or_set" {
        "get"
    } else {
        cache_operation.unwrap_or(operation)
    };
    let host_function = if let Some(operation) = cache_operation {
        format!("keyvalue::cache::{}", operation.replace('_', "-"))
    } else if matches!(
        operation,
        "get_many" | "get_keys" | "set_many" | "delete_many"
    ) {
        format!("keyvalue::eventual_batch::{operation}")
    } else {
        format!("keyvalue::eventual::{operation}")
    };
    let faults = KeyValueStorageFaults::default();
    let wrapped = faults.clone();
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_key_value_storage: Some(Arc::new(move |inner| {
                Arc::new(FaultInjectingKeyValueStorage::new(inner, wrapped.clone()))
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, guest)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_typed::<()>(
            &component,
            &agent,
            "kv_prepare",
            data_value!(
                if cache_operation.is_some() {
                    "__golem_wasi_keyvalue_cache"
                } else {
                    "repair-store"
                }
                .to_string(),
                "repair-key".to_string(),
                if matches!(operation, "set" | "set_many" | "cache_set") {
                    vec![42u8, 99]
                } else {
                    vec![0u8, 255, 17, 3, 128]
                }
            ),
        )
        .await?;
    let calls_before = if matches!(
        provider_operation,
        "exists" | "delete" | "get_keys" | "delete_many"
    ) {
        faults.calls(provider_operation)
    } else {
        faults.entity_calls(provider_operation, "custom")
    };
    let gate = faults.gate_next_pass(provider_operation);
    let key = IdempotencyKey::fresh();
    let args = if operation == "cache_set" {
        data_value!(
            "repair-key".to_string(),
            vec![0u8, 255, 17, 3, 128],
            Some(73001u32)
        )
    } else if cache_operation.is_some() {
        data_value!("repair-key".to_string())
    } else if operation == "get_keys" {
        data_value!("repair-store".to_string())
    } else if operation == "set_many" {
        data_value!(
            "repair-store".to_string(),
            vec![("repair-key".to_string(), vec![0u8, 255, 17, 3, 128])]
        )
    } else if operation == "set" {
        data_value!(
            "repair-store".to_string(),
            "repair-key".to_string(),
            vec![0u8, 255, 17, 3, 128]
        )
    } else if matches!(operation, "get_many" | "delete_many") {
        data_value!(
            "repair-store".to_string(),
            vec![
                "repair-key".to_string(),
                "missing".to_string(),
                "repair-key".to_string()
            ]
        )
    } else {
        data_value!("repair-store".to_string(), "repair-key".to_string())
    };
    executor
        .invoke_agent_with_key(&component, &agent, &key, &method, args.clone())
        .await?;
    within(GATE_TIMEOUT, "incomplete exists provider", gate.entered()).await?;
    executor.commit_oplog(&worker.agent_id).await?;
    let before = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let invocations = before.method_starts(&method);
    assert_eq!(invocations.len(), 1);
    let invocation = invocations[0].oplog_index;
    let starts = before
        .starts_of(&host_function)
        .into_iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(start)
                if start.invocation_id.is_some_and(|id| id.anchor == invocation))
        })
        .collect::<Vec<_>>();
    assert_eq!(starts.len(), 1);
    let start = starts[0].oplog_index;
    assert_eq!(before.call(start).terminal_count(), 0);
    let executor = executor.restart(Teardown::Drop).await?;
    if matches!(operation, "set" | "delete" | "set_many" | "delete_many") {
        gate.release();
    }
    within(GATE_TIMEOUT, "old exists provider disposal", gate.exited()).await?;
    if matches!(operation, "exists" | "cache_exists") {
        let result: Result<bool, String> = within(
            GATE_TIMEOUT,
            "repaired exists",
            executor.invoke_and_await_typed_with_key(&component, &agent, &key, &method, args),
        )
        .await??;
        assert_eq!(result, Ok(true));
    } else if matches!(operation, "get" | "cache_get" | "cache_get_or_set") {
        let result: Result<Option<Vec<u8>>, String> = within(
            GATE_TIMEOUT,
            "repaired get",
            executor.invoke_and_await_typed_with_key(&component, &agent, &key, &method, args),
        )
        .await??;
        assert_eq!(result, Ok(Some(vec![0u8, 255, 17, 3, 128])));
    } else if operation == "get_many" {
        let result: Result<Vec<Option<Vec<u8>>>, String> = within(
            GATE_TIMEOUT,
            "repaired get-many",
            executor.invoke_and_await_typed_with_key(&component, &agent, &key, &method, args),
        )
        .await??;
        assert_eq!(
            result,
            Ok(vec![
                Some(vec![0u8, 255, 17, 3, 128]),
                None,
                Some(vec![0u8, 255, 17, 3, 128])
            ])
        );
    } else if operation == "get_keys" {
        let result: Result<Vec<String>, String> = within(
            GATE_TIMEOUT,
            "repaired keys",
            executor.invoke_and_await_typed_with_key(&component, &agent, &key, &method, args),
        )
        .await??;
        assert_eq!(result, Ok(vec!["repair-key".to_string()]));
    } else {
        let result: Result<(), String> = within(
            GATE_TIMEOUT,
            "repaired set",
            executor.invoke_and_await_typed_with_key(&component, &agent, &key, &method, args),
        )
        .await??;
        assert_eq!(result, Ok(()));
        let bytes: Result<Option<Vec<u8>>, String> = executor
            .invoke_and_await_typed(
                &component,
                &agent,
                "kv_get",
                data_value!(
                    if cache_operation.is_some() {
                        "__golem_wasi_keyvalue_cache"
                    } else {
                        "repair-store"
                    }
                    .to_string(),
                    "repair-key".to_string()
                ),
            )
            .await?;
        assert_eq!(
            bytes,
            Ok(
                if matches!(operation, "delete" | "delete_many" | "cache_delete") {
                    None
                } else {
                    Some(vec![0u8, 255, 17, 3, 128])
                }
            )
        );
    }
    assert_eq!(
        if matches!(
            provider_operation,
            "exists" | "delete" | "get_keys" | "delete_many"
        ) {
            faults.calls(provider_operation)
        } else {
            faults.entity_calls(provider_operation, "custom")
        },
        calls_before + 2
    );
    executor
        .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let starts = entries
        .starts_of(&host_function)
        .into_iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(start)
                if start.invocation_id.is_some_and(|id| id.anchor == invocation))
        })
        .collect::<Vec<_>>();
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].oplog_index, start);
    assert_eq!(entries.call(start).ends.len(), 1);
    assert_eq!(entries.call(start).deliveries.len(), 1);
    OplogShape::of(&entries).assert_settled();
    let executor = executor.restart(Teardown::Drop).await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!())
            .await?,
        0
    );
    assert_eq!(
        if matches!(
            provider_operation,
            "exists" | "delete" | "get_keys" | "delete_many"
        ) {
            faults.calls(provider_operation)
        } else {
            faults.entity_calls(provider_operation, "custom")
        },
        calls_before + 2
    );
    Ok(())
}

rust_guest_test!(
    incomplete_keyvalue_exists_repairs_its_original_start,
    incomplete_keyvalue_calls_repair_the_original_start("exists")
);
rust_guest_test!(
    incomplete_keyvalue_get_repairs_its_original_start,
    incomplete_keyvalue_calls_repair_the_original_start("get")
);
rust_guest_test!(
    incomplete_keyvalue_set_repairs_its_original_start,
    incomplete_keyvalue_calls_repair_the_original_start("set")
);
rust_guest_test!(
    incomplete_keyvalue_delete_repairs_its_original_start,
    incomplete_keyvalue_calls_repair_the_original_start("delete")
);
rust_guest_test!(
    incomplete_keyvalue_get_many_repairs_its_original_start,
    incomplete_keyvalue_calls_repair_the_original_start("get_many")
);
rust_guest_test!(
    incomplete_keyvalue_get_keys_repairs_its_original_start,
    incomplete_keyvalue_calls_repair_the_original_start("get_keys")
);
rust_guest_test!(
    incomplete_keyvalue_set_many_repairs_its_original_start,
    incomplete_keyvalue_calls_repair_the_original_start("set_many")
);
rust_guest_test!(
    incomplete_keyvalue_delete_many_repairs_its_original_start,
    incomplete_keyvalue_calls_repair_the_original_start("delete_many")
);
rust_guest_test!(
    incomplete_keyvalue_cache_get_repairs_its_original_start,
    incomplete_keyvalue_calls_repair_the_original_start("cache_get")
);
rust_guest_test!(
    incomplete_keyvalue_cache_exists_repairs_its_original_start,
    incomplete_keyvalue_calls_repair_the_original_start("cache_exists")
);
rust_guest_test!(
    incomplete_keyvalue_cache_set_repairs_its_original_start,
    incomplete_keyvalue_calls_repair_the_original_start("cache_set")
);
rust_guest_test!(
    incomplete_keyvalue_cache_get_or_set_repairs_its_original_start,
    incomplete_keyvalue_calls_repair_the_original_start("cache_get_or_set")
);
rust_guest_test!(
    incomplete_keyvalue_cache_delete_repairs_its_original_start,
    incomplete_keyvalue_calls_repair_the_original_start("cache_delete")
);

async fn a_cancelled_keyvalue_deletion_retains_its_retries_and_completion(
    operation: &'static str,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    guest: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let method = format!("drop_pending_kv_{operation}");
    let host_function = if operation == "delete_many" {
        "keyvalue::eventual_batch::delete_many"
    } else {
        "keyvalue::eventual::delete"
    };
    for (during_start, fail_first) in [(true, false), (false, false), (false, true)] {
        let faults = KeyValueStorageFaults::default();
        let wrapped = faults.clone();
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_key_value_storage: Some(Arc::new(move |inner| {
                    Arc::new(FaultInjectingKeyValueStorage::new(inner, wrapped.clone()))
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        for key in ["target", "untouched"] {
            executor
                .invoke_and_await_typed::<()>(
                    &component,
                    &agent,
                    "kv_prepare",
                    data_value!(
                        "retained-delete-store".to_string(),
                        key.to_string(),
                        vec![0u8, 255, 17]
                    ),
                )
                .await?;
        }
        let cancel: PromiseId = executor
            .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
            .await?;
        let mut output = executor.make_worker_log_event_stream(&worker).await?;
        let gate = if fail_first {
            faults.gate_next(
                operation,
                KeyValueStorageError::other("transient retained delete failure"),
            )
        } else {
            faults.gate_next_pass(operation)
        };
        let initiation = if during_start {
            let predicate: fn(&OplogEntry) -> bool = if operation == "delete_many" {
                |entry| {
                    matches!(
                        entry,
                        OplogEntry::Start {
                            function_name: HostFunctionName::KeyvalueEventualBatchDeleteMany,
                            ..
                        }
                    )
                }
            } else {
                |entry| {
                    matches!(
                        entry,
                        OplogEntry::Start {
                            function_name: HostFunctionName::KeyvalueEventualDelete,
                            ..
                        }
                    )
                }
            };
            Some(
                executor
                    .gate_after_next_append(&worker.agent_id, predicate)
                    .await,
            )
        } else {
            None
        };
        let key = IdempotencyKey::fresh();
        let args = data_value!(during_start, cancel.clone());
        executor
            .invoke_agent_with_key(&component, &agent, &key, &method, args.clone())
            .await?;
        if let Some(mut initiation) = initiation {
            within(GATE_TIMEOUT, "delete Start admission", initiation.entered()).await?;
            assert_eq!(faults.calls(operation), 0);
            drop(initiation);
        }
        within(
            GATE_TIMEOUT,
            "retained delete provider entry",
            gate.entered(),
        )
        .await?;
        if !during_start {
            executor
                .complete_promise(&component.environment_id, &cancel, vec![])
                .await?;
        }
        output
            .wait_for_stdout("keyvalue delete future dropped\n", GATE_TIMEOUT)
            .await?;
        let sibling: u64 = within(
            GATE_TIMEOUT,
            "sibling while abandoned delete remains held",
            executor.invoke_and_await_typed(
                &component,
                &agent,
                "add_when_released",
                data_value!(Option::<PromiseId>::None, 7u64),
            ),
        )
        .await??;
        assert_eq!(sibling, 7);
        gate.release();
        let result: bool = executor
            .invoke_and_await_typed_with_key(&component, &agent, &key, &method, args)
            .await?;
        assert!(!result);
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let attempts = if fail_first { 2 } else { 1 };
        assert_eq!(faults.calls(operation), attempts);
        for (key, expected) in [("target", None), ("untouched", Some(vec![0u8, 255, 17]))] {
            let stored: Result<Option<Vec<u8>>, String> = executor
                .invoke_and_await_typed(
                    &component,
                    &agent,
                    "kv_get",
                    data_value!("retained-delete-store".to_string(), key.to_string()),
                )
                .await?;
            assert_eq!(
                stored,
                Ok(expected),
                "check retained delete before reconstruction"
            );
        }
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let starts = history.starts_of(host_function);
        assert_eq!(starts.len(), 1);
        let PublicOplogEntry::Start(start) = &starts[0].entry else {
            unreachable!()
        };
        assert_eq!(
            start
                .invocation_id
                .expect("retained delete attribution")
                .anchor,
            history.method_starts(&method)[0].oplog_index
        );
        let call = history.call(starts[0].oplog_index);
        assert_eq!(call.ends.len(), 1);
        assert_eq!(call.discards.len(), 1);
        assert!(call.deliveries.is_empty());
        assert!(call.cancellations.is_empty());
        OplogShape::of(&history).assert_settled();
        let executor = executor.restart(Teardown::Drop).await?;
        assert_eq!(
            executor
                .invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!())
                .await?,
            7
        );
        assert_eq!(
            faults.calls(operation),
            attempts,
            "discarded completed delete must not repeat on replay"
        );
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        OplogShape::of(&executor.get_oplog(&worker, OplogIndex::INITIAL).await?).assert_settled();
    }
    Ok(())
}

rust_guest_test!(
    a_cancelled_keyvalue_delete_retains_its_retries_and_completion,
    a_cancelled_keyvalue_deletion_retains_its_retries_and_completion("delete")
);
rust_guest_test!(
    a_cancelled_keyvalue_delete_many_retains_its_retries_and_completion,
    a_cancelled_keyvalue_deletion_retains_its_retries_and_completion("delete_many")
);

async fn a_cancelled_keyvalue_write_retains_its_snapshot_retries_and_completion(
    operation: &'static str,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    guest: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let method = format!("drop_pending_kv_{operation}");
    let host_function = if operation == "set_many" {
        "keyvalue::eventual_batch::set_many"
    } else {
        "keyvalue::eventual::set"
    };
    for (during_start, fail_first) in [(true, false), (false, false), (false, true)] {
        let faults = KeyValueStorageFaults::default();
        let wrapped = faults.clone();
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_key_value_storage: Some(Arc::new(move |inner| {
                    Arc::new(FaultInjectingKeyValueStorage::new(inner, wrapped.clone()))
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        let cancel: PromiseId = executor
            .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
            .await?;
        let mut output = executor.make_worker_log_event_stream(&worker).await?;
        let gate = if fail_first {
            faults.gate_next(
                operation,
                KeyValueStorageError::other("transient retained set failure"),
            )
        } else {
            faults.gate_next_pass(operation)
        };
        let initiation = if during_start {
            let predicate: fn(&OplogEntry) -> bool = if operation == "set_many" {
                |entry| {
                    matches!(
                        entry,
                        OplogEntry::Start {
                            function_name: HostFunctionName::KeyvalueEventualBatchSetMany,
                            ..
                        }
                    )
                }
            } else {
                |entry| {
                    matches!(
                        entry,
                        OplogEntry::Start {
                            function_name: HostFunctionName::KeyvalueEventualSet,
                            ..
                        }
                    )
                }
            };
            Some(
                executor
                    .gate_after_next_append(&worker.agent_id, predicate)
                    .await,
            )
        } else {
            None
        };
        let key = IdempotencyKey::fresh();
        let args = data_value!(during_start, cancel.clone());
        executor
            .invoke_agent_with_key(&component, &agent, &key, &method, args.clone())
            .await?;
        if let Some(mut initiation) = initiation {
            within(GATE_TIMEOUT, "set Start admission", initiation.entered()).await?;
            assert_eq!(faults.entity_calls(operation, "custom"), 0);
            drop(initiation);
        }
        within(GATE_TIMEOUT, "retained set provider entry", gate.entered()).await?;
        if !during_start {
            executor
                .complete_promise(&component.environment_id, &cancel, vec![])
                .await?;
        }
        output
            .wait_for_stdout("keyvalue future dropped\n", GATE_TIMEOUT)
            .await?;
        let sibling: u64 = within(
            GATE_TIMEOUT,
            "sibling while abandoned set remains held",
            executor.invoke_and_await_typed(
                &component,
                &agent,
                "add_when_released",
                data_value!(Option::<PromiseId>::None, 7u64),
            ),
        )
        .await??;
        assert_eq!(sibling, 7);
        gate.release();
        let observed: bool = executor
            .invoke_and_await_typed_with_key(&component, &agent, &key, &method, args)
            .await?;
        assert!(!observed);
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let attempts = if operation == "set_many" {
            if fail_first { 3 } else { 2 }
        } else if during_start || fail_first {
            2
        } else {
            1
        };
        assert_eq!(faults.entity_calls(operation, "custom"), attempts);
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let starts = history.starts_of(host_function);
        assert_eq!(
            starts.len(),
            if during_start || operation == "set_many" {
                2
            } else {
                1
            }
        );
        let original = starts
            .iter()
            .find(|entry| {
                let PublicOplogEntry::Start(start) = &entry.entry else {
                    unreachable!()
                };
                if operation == "set_many" {
                    HostRequestKVBucketAndKeySizePairs::from_value(
                        start.request.as_ref().unwrap().value(),
                    )
                    .unwrap()
                    .keys[0]
                        .0
                        == "original"
                } else {
                    HostRequestKVBucketKeyAndSize::from_value(
                        start.request.as_ref().expect("set request").value(),
                    )
                    .expect("valid set request")
                    .key == "original"
                }
            })
            .expect("original set Start");
        let PublicOplogEntry::Start(start) = &original.entry else {
            unreachable!()
        };
        if operation == "set_many" {
            let request = HostRequestKVBucketAndKeySizePairs::from_value(
                start.request.as_ref().unwrap().value(),
            )?;
            assert_eq!(
                request.keys,
                vec![("original".to_string(), 5), ("second".to_string(), 2)]
            );
        } else {
            assert_eq!(
                HostRequestKVBucketKeyAndSize::from_value(
                    start.request.as_ref().unwrap().value(),
                )?
                .length,
                5
            );
        }
        assert_eq!(
            start
                .invocation_id
                .expect("retained set attribution")
                .anchor,
            history.method_starts(&method)[0].oplog_index
        );
        let call = history.call(original.oplog_index);
        assert_eq!(call.ends.len(), 1);
        assert_eq!(call.discards.len(), 1);
        assert!(call.cancellations.is_empty());
        assert!(call.deliveries.is_empty());
        OplogShape::of(&history).assert_settled();
        // Check the live effect before teardown, not a write repaired by reconstruction.
        let bytes: Result<Option<Vec<u8>>, String> = executor
            .invoke_and_await_typed(
                &component,
                &agent,
                "kv_get",
                data_value!("retained-store".to_string(), "original".to_string()),
            )
            .await?;
        assert_eq!(bytes, Ok(Some(vec![0, 255, 17, 3, 128])));
        if during_start || operation == "set_many" {
            let extended: Result<Option<Vec<u8>>, String> = executor
                .invoke_and_await_typed(
                    &component,
                    &agent,
                    "kv_get",
                    data_value!("retained-store".to_string(), "extended".to_string()),
                )
                .await?;
            assert_eq!(extended, Ok(Some(vec![0, 255, 17, 3, 128, 7, 19])));
        }
        if operation == "set_many" {
            for (key, expected) in [
                ("second", vec![41u8, 9]),
                ("second-extended", vec![41u8, 9, 8, 0, 211]),
            ] {
                let stored: Result<Option<Vec<u8>>, String> = executor
                    .invoke_and_await_typed(
                        &component,
                        &agent,
                        "kv_get",
                        data_value!("retained-store".to_string(), key.to_string()),
                    )
                    .await?;
                assert_eq!(stored, Ok(Some(expected)));
            }
        }
        let executor = executor.restart(Teardown::Drop).await?;
        assert_eq!(
            executor
                .invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!())
                .await?,
            7
        );
        assert_eq!(
            faults.entity_calls(operation, "custom"),
            attempts,
            "completed discarded replay must not write"
        );
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        OplogShape::of(&executor.get_oplog(&worker, OplogIndex::INITIAL).await?).assert_settled();
    }
    Ok(())
}

rust_guest_test!(
    a_cancelled_keyvalue_set_retains_its_snapshot_retries_and_completion,
    a_cancelled_keyvalue_write_retains_its_snapshot_retries_and_completion("set")
);
rust_guest_test!(
    a_cancelled_keyvalue_set_many_retains_its_snapshot_retries_and_completion,
    a_cancelled_keyvalue_write_retains_its_snapshot_retries_and_completion("set_many")
);

async fn a_pending_blobstore_call_yields_to_a_sibling_and_replays_without_storage(
    operation: &'static str,
    cases: &[(bool, bool)],
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_sdk_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    for &(fail_first, missing) in cases {
        let method = format!("blob_{operation}");
        let gate = Arc::new(GatedBlobProvider {
            entered: Notify::new(),
            release: Semaphore::new(0),
            calls: AtomicUsize::new(0),
            provider_dropped: CancellationToken::new(),
            fail_first,
            operation,
            enabled: AtomicBool::new(matches!(operation, "container_exists" | "create_container")),
        });
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_blob_storage: Some(gate.clone().wrap_blob_storage()),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_sdk_rust)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        let read = IdempotencyKey::fresh();
        let container = if !matches!(operation, "container_exists" | "create_container")
            && !(operation == "delete_container" && missing)
        {
            executor
                .invoke_and_await_typed::<()>(
                    &component,
                    &agent,
                    "blob_prepare_container",
                    data_value!("present-container".to_string()),
                )
                .await?;
            if matches!(operation, "copy_object" | "move_object") {
                executor
                    .invoke_and_await_typed::<()>(
                        &component,
                        &agent,
                        "blob_prepare_container",
                        data_value!("present-container-target".to_string()),
                    )
                    .await?;
            }
            gate.enabled.store(true, Ordering::SeqCst);
            "present-container"
        } else {
            "missing-container"
        };
        gate.enabled.store(true, Ordering::SeqCst);
        let args = if matches!(operation, "has_object" | "object_info" | "get_data") {
            data_value!(
                container.to_string(),
                if missing {
                    "missing-object"
                } else {
                    "present-object"
                }
                .to_string()
            )
        } else {
            data_value!(container.to_string())
        };
        executor
            .invoke_agent_with_key(&component, &agent, &read, &method, args.clone())
            .await?;
        within(
            GATE_TIMEOUT,
            "blobstore provider entry",
            gate.entered.notified(),
        )
        .await?;

        let sibling = within(
            GATE_TIMEOUT,
            "the sibling to finish while the blobstore provider is held",
            executor.invoke_and_await_typed::<u64>(
                &component,
                &agent,
                "add_when_released",
                data_value!(Option::<PromiseId>::None, 7u64),
            ),
        )
        .await;
        // Release even when the sibling stalls, so the failed baseline can shut down normally.
        gate.release.add_permits(if fail_first { 2 } else { 1 });
        assert_eq!(sibling??, 7);
        let exists: bool = within(
            GATE_TIMEOUT,
            "the original blobstore read",
            executor.invoke_and_await_typed_with_key(&component, &agent, &read, &method, args),
        )
        .await??;
        assert_eq!(
            exists,
            operation != "container_exists" && (!missing || operation == "delete_container")
        );
        let attempts = if fail_first { 2 } else { 1 };
        assert_eq!(gate.calls.load(Ordering::SeqCst), attempts);
        if operation == "write_data" {
            assert!(
                executor
                    .invoke_and_await_typed::<bool>(
                        &component,
                        &agent,
                        "blob_check_object",
                        data_value!(container.to_string(), "written-object".to_string()),
                    )
                    .await?
            );
        }
        if operation == "delete_object" {
            for (object, expected) in [("present-object", false), ("second-object", true)] {
                let exists: bool = executor
                    .invoke_and_await_typed(
                        &component,
                        &agent,
                        "blob_has_object",
                        data_value!(container.to_string(), object.to_string()),
                    )
                    .await?;
                assert_eq!(exists, expected);
            }
        }
        if matches!(operation, "clear" | "delete_objects") {
            assert!(
                executor
                    .invoke_and_await_typed::<bool>(
                        &component,
                        &agent,
                        "blob_is_empty",
                        data_value!(container.to_string())
                    )
                    .await?
            );
        }
        if operation == "delete_container" {
            let remains: bool = executor
                .invoke_and_await_typed(
                    &component,
                    &agent,
                    "blob_container_exists",
                    data_value!(container.to_string()),
                )
                .await?;
            assert!(!remains, "deletion must remove the populated container");
        }
        if matches!(operation, "copy_object" | "move_object") {
            assert!(
                executor
                    .invoke_and_await_typed::<bool>(
                        &component,
                        &agent,
                        "blob_check_object",
                        data_value!(format!("{container}-target"), "second-object".to_string()),
                    )
                    .await?
            );
            let remains: bool = executor
                .invoke_and_await_typed(
                    &component,
                    &agent,
                    "blob_has_object",
                    data_value!(container.to_string(), "present-object".to_string()),
                )
                .await?;
            assert_eq!(remains, operation == "copy_object");
        }
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;

        let executor = executor.restart(Teardown::Drop).await?;
        let total: u64 = executor
            .invoke_and_await_typed(&component, &agent, "total", data_value!())
            .await?;
        assert_eq!(total, 7);
        assert_eq!(
            gate.calls.load(Ordering::SeqCst),
            attempts,
            "completed replay must not read storage"
        );
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let interface = if matches!(
            operation,
            "has_object"
                | "object_info"
                | "get_data"
                | "list_objects"
                | "clear"
                | "delete_object"
                | "delete_objects"
                | "write_data"
        ) {
            "container"
        } else {
            "blobstore"
        };
        let function = if operation == "list_objects" {
            "list_object"
        } else {
            operation
        };
        let invocations = history.method_starts(&method);
        assert_eq!(invocations.len(), 1);
        let reads = history
            .starts_of(&format!("blobstore::{interface}::{function}"))
            .into_iter()
            .filter(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Start(start)
                if start.invocation_id.is_some_and(|id| id.anchor == invocations[0].oplog_index))
            })
            .collect::<Vec<_>>();
        assert_eq!(reads.len(), 1);
        let PublicOplogEntry::Start(read_start) = &reads[0].entry else {
            unreachable!()
        };
        assert_eq!(
            read_start.invocation_id.expect("read attribution").anchor,
            invocations[0].oplog_index
        );
        let call = history.call(reads[0].oplog_index);
        assert_eq!(call.ends.len(), 1);
        assert_eq!(call.deliveries.len(), 1);
        assert!(call.cancellations.is_empty());
        OplogShape::of(&history).assert_settled();
    }
    Ok(())
}

rust_guest_test!(
    a_pending_blobstore_create_container_yields_to_a_sibling_and_replays_without_storage,
    a_pending_blobstore_call_yields_to_a_sibling_and_replays_without_storage(
        "create_container",
        &[(false, false), (true, false)]
    )
);
rust_guest_test!(
    a_pending_blobstore_delete_container_yields_to_a_sibling_and_replays_without_storage,
    a_pending_blobstore_call_yields_to_a_sibling_and_replays_without_storage(
        "delete_container",
        &[(false, false), (true, false), (false, true)]
    )
);
rust_guest_test!(
    a_pending_blobstore_copy_object_yields_to_a_sibling_and_replays_without_storage,
    a_pending_blobstore_call_yields_to_a_sibling_and_replays_without_storage(
        "copy_object",
        &[(false, false), (true, false)]
    )
);
rust_guest_test!(
    a_pending_blobstore_move_object_yields_to_a_sibling_and_replays_without_storage,
    a_pending_blobstore_call_yields_to_a_sibling_and_replays_without_storage(
        "move_object",
        &[(false, false), (true, false)]
    )
);
rust_guest_test!(
    a_pending_blobstore_clear_yields_to_a_sibling_and_replays_without_storage,
    a_pending_blobstore_call_yields_to_a_sibling_and_replays_without_storage(
        "clear",
        &[(false, false), (true, false)]
    )
);
rust_guest_test!(
    a_pending_blobstore_delete_object_yields_to_a_sibling_and_replays_without_storage,
    a_pending_blobstore_call_yields_to_a_sibling_and_replays_without_storage(
        "delete_object",
        &[(false, false), (true, false)]
    )
);
rust_guest_test!(
    a_pending_blobstore_delete_objects_yields_to_a_sibling_and_replays_without_storage,
    a_pending_blobstore_call_yields_to_a_sibling_and_replays_without_storage(
        "delete_objects",
        &[(false, false), (true, false)]
    )
);
rust_guest_test!(
    a_pending_blobstore_write_data_yields_to_a_sibling_and_replays_without_storage,
    a_pending_blobstore_call_yields_to_a_sibling_and_replays_without_storage(
        "write_data",
        &[(false, false), (true, false)]
    )
);
rust_guest_test!(
    a_pending_blobstore_container_exists_yields_to_a_sibling_and_replays_without_storage,
    a_pending_blobstore_call_yields_to_a_sibling_and_replays_without_storage(
        "container_exists",
        &[(false, false), (true, false)]
    )
);
rust_guest_test!(
    a_pending_blobstore_get_container_yields_to_a_sibling_and_replays_without_storage,
    a_pending_blobstore_call_yields_to_a_sibling_and_replays_without_storage(
        "get_container",
        &[(false, false), (true, false)]
    )
);
rust_guest_test!(
    a_pending_blobstore_has_object_yields_to_a_sibling_and_replays_without_storage,
    a_pending_blobstore_call_yields_to_a_sibling_and_replays_without_storage(
        "has_object",
        &[(false, false), (true, false), (false, true)]
    )
);
rust_guest_test!(
    a_pending_blobstore_object_info_yields_to_a_sibling_and_replays_without_storage,
    a_pending_blobstore_call_yields_to_a_sibling_and_replays_without_storage(
        "object_info",
        &[(false, false), (true, false), (false, true)]
    )
);
rust_guest_test!(
    a_pending_blobstore_get_data_yields_to_a_sibling_and_replays_without_storage,
    a_pending_blobstore_call_yields_to_a_sibling_and_replays_without_storage(
        "get_data",
        &[(false, false), (true, false), (false, true)]
    )
);
rust_guest_test!(
    a_pending_blobstore_list_objects_yields_to_a_sibling_and_replays_without_storage,
    a_pending_blobstore_call_yields_to_a_sibling_and_replays_without_storage(
        "list_objects",
        &[(false, false), (true, false)]
    )
);

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_refused_blob_delete_end_returns_a_guest_error(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, guest)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_typed::<()>(
            &component,
            &agent,
            "blob_prepare_container",
            data_value!("refused-delete".to_string()),
        )
        .await?;
    let (entered, release) = executor.gate_next_oplog_function_end(
        &worker.agent_id,
        HostFunctionName::BlobstoreContainerDeleteObject,
        true,
    );
    let invocation = executor.spawn_invoke_and_await(
        &component,
        &agent,
        "blob_delete_object",
        data_value!("refused-delete".to_string()),
    );
    within(GATE_TIMEOUT, "the refused delete-object End", entered).await??;
    release.send(()).unwrap();
    let result = within(
        SETTLE_TIMEOUT,
        "the guest-visible delete failure",
        invocation,
    )
    .await???;
    assert!(!bool::from_value(result.value().expect("boolean result"))?);
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn blobstore_listing_snapshots_close_when_empty_or_partly_dropped(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let gate = Arc::new(GatedBlobProvider {
        entered: Notify::new(),
        release: Semaphore::new(3),
        calls: AtomicUsize::new(0),
        provider_dropped: CancellationToken::new(),
        fail_first: false,
        operation: "list_objects",
        enabled: AtomicBool::new(false),
    });
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_blob_storage: Some(gate.clone().wrap_blob_storage()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_typed::<()>(
            &component,
            &agent,
            "blob_prepare_container",
            data_value!("listing".to_string()),
        )
        .await?;
    gate.enabled.store(true, Ordering::SeqCst);
    assert!(
        within(
            GATE_TIMEOUT,
            "partial and empty listing completion",
            executor.invoke_and_await_typed::<bool>(
                &component,
                &agent,
                "blob_list_snapshot_checks",
                data_value!("listing".to_string())
            )
        )
        .await??
    );
    assert_eq!(gate.calls.load(Ordering::SeqCst), 3);
    executor
        .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    let executor = executor.restart(Teardown::Drop).await?;
    let total: u64 = executor
        .invoke_and_await_typed(&component, &agent, "total", data_value!())
        .await?;
    assert_eq!(total, 0);
    assert_eq!(
        gate.calls.load(Ordering::SeqCst),
        3,
        "listing replay must use the recorded snapshots"
    );
    executor
        .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    for start in history.starts_of("blobstore::container::list_object") {
        let call = history.call(start.oplog_index);
        assert_eq!(call.ends.len(), 1);
        assert_eq!(call.deliveries.len(), 1);
    }
    OplogShape::of(&history).assert_settled();
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_cancelled_blobstore_read_settles_and_replays_without_storage(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for operation in ["container_exists", "get_data", "list_objects"] {
        let gate = Arc::new(GatedBlobProvider {
            entered: Notify::new(),
            release: Semaphore::new(0),
            calls: AtomicUsize::new(0),
            provider_dropped: CancellationToken::new(),
            fail_first: false,
            operation,
            enabled: AtomicBool::new(operation == "container_exists"),
        });
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_blob_storage: Some(gate.clone().wrap_blob_storage()),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_sdk_rust)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        if operation != "container_exists" {
            executor
                .invoke_and_await_typed::<()>(
                    &component,
                    &agent,
                    "blob_prepare_container",
                    data_value!("cancelled-container".to_string()),
                )
                .await?;
            gate.enabled.store(true, Ordering::SeqCst);
        }
        let cancel: PromiseId = executor
            .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
            .await?;
        let key = IdempotencyKey::fresh();
        let args = data_value!(
            operation.to_string(),
            "cancelled-container".to_string(),
            cancel.clone()
        );
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                &key,
                "drop_pending_blob_call",
                args.clone(),
            )
            .await?;
        within(
            GATE_TIMEOUT,
            "the cancellable blobstore provider entry",
            gate.entered.notified(),
        )
        .await?;
        assert!(!gate.provider_dropped.is_cancelled());
        executor
            .complete_promise(&component.environment_id, &cancel, vec![])
            .await?;
        let completed: bool = within(
            GATE_TIMEOUT,
            "guest cancellation without releasing storage",
            executor.invoke_and_await_typed_with_key(
                &component,
                &agent,
                &key,
                "drop_pending_blob_call",
                args,
            ),
        )
        .await??;
        assert!(!completed);
        within(
            GATE_TIMEOUT,
            "the cancelled storage provider to be disposed",
            gate.provider_dropped.cancelled(),
        )
        .await?;
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let function = match operation {
            "container_exists" => "blobstore::blobstore::container_exists",
            "get_data" => "blobstore::container::get_data",
            "list_objects" => "blobstore::container::list_object",
            _ => unreachable!(),
        };
        let starts = entries.starts_of(function);
        assert_eq!(starts.len(), 1);
        let start = starts[0].oplog_index;
        let call = entries.call(start);
        assert_eq!(call.cancellations.len(), 1);
        assert!(call.ends.is_empty());
        assert!(call.deliveries.is_empty());
        assert!(call.discards.is_empty());
        OplogShape::of(&entries).assert_settled();

        let executor = executor.restart(Teardown::Drop).await?;
        let total: u64 = executor
            .invoke_and_await_typed(&component, &agent, "total", data_value!())
            .await?;
        assert_eq!(total, 0);
        assert_eq!(
            gate.calls.load(Ordering::SeqCst),
            1,
            "cancelled replay must not call storage"
        );
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        OplogShape::of(&entries).assert_settled();
    }
    Ok(())
}

async fn a_cancelled_blobstore_mutation_retains_initiation_retries_and_completion(
    operation: &'static str,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_sdk_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    for (during_start, fail_first) in [(true, false), (false, false), (false, true)] {
        let gate = Arc::new(GatedBlobProvider {
            entered: Notify::new(),
            release: Semaphore::new(0),
            calls: AtomicUsize::new(0),
            provider_dropped: CancellationToken::new(),
            fail_first,
            operation,
            enabled: AtomicBool::new(operation == "create_container"),
        });
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_blob_storage: Some(gate.clone().wrap_blob_storage()),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_sdk_rust)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        if operation != "create_container" {
            executor
                .invoke_and_await_typed::<()>(
                    &component,
                    &agent,
                    "blob_prepare_container",
                    data_value!("retained-container".to_string()),
                )
                .await?;
            if matches!(operation, "copy_object" | "move_object") {
                executor
                    .invoke_and_await_typed::<()>(
                        &component,
                        &agent,
                        "blob_prepare_container",
                        data_value!("retained-container-target".to_string()),
                    )
                    .await?;
            }
            gate.enabled.store(true, Ordering::SeqCst);
        }
        let cancel: PromiseId = executor
            .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
            .await?;
        let mut output = executor.make_worker_log_event_stream(&worker).await?;
        let mut initiation = if during_start {
            Some(
                executor
                    .gate_after_next_append(&worker.agent_id, |entry| {
                        matches!(entry, OplogEntry::Start { function_name, .. }
                            if matches!(function_name,
                                HostFunctionName::BlobstoreBlobstoreCreateContainer
                                | HostFunctionName::BlobstoreBlobstoreDeleteContainer
                                | HostFunctionName::BlobstoreBlobstoreCopyObject
                                | HostFunctionName::BlobstoreBlobstoreMoveObject))
                            || matches!(
                                entry,
                                OplogEntry::Start {
                                    function_name: HostFunctionName::BlobstoreContainerClear
                                        | HostFunctionName::BlobstoreContainerDeleteObject
                                        | HostFunctionName::BlobstoreContainerDeleteObjects
                                        | HostFunctionName::BlobstoreContainerWriteData,
                                    ..
                                }
                            )
                    })
                    .await,
            )
        } else {
            None
        };
        let key = IdempotencyKey::fresh();
        let args = data_value!(
            if during_start {
                match operation {
                    "create_container" => "drop_initiating_create",
                    "delete_container" => "drop_initiating_delete",
                    "copy_object" => "drop_initiating_copy",
                    "move_object" => "drop_initiating_move",
                    "clear" => "drop_initiating_clear",
                    "delete_object" => "drop_initiating_delete_object",
                    "delete_objects" => "drop_initiating_delete_objects",
                    "write_data" => "drop_initiating_write_data",
                    _ => unreachable!(),
                }
            } else {
                operation
            }
            .to_string(),
            "retained-container".to_string(),
            cancel.clone()
        );
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                &key,
                "drop_pending_blob_call",
                args.clone(),
            )
            .await?;
        if let Some(mut initiation) = initiation.take() {
            within(
                GATE_TIMEOUT,
                "the create Start admission receipt",
                initiation.entered(),
            )
            .await?;
            assert_eq!(gate.calls.load(Ordering::SeqCst), 0);
            // Start admission holds the wallet boundary. The guest drops locally after its
            // first pending poll; release admission before observing its durable stdout.
            drop(initiation);
            within(
                GATE_TIMEOUT,
                "provider entry after cancelled initiation",
                gate.entered.notified(),
            )
            .await?;
        } else {
            within(
                GATE_TIMEOUT,
                "the retained create provider entry",
                gate.entered.notified(),
            )
            .await?;
            executor
                .complete_promise(&component.environment_id, &cancel, vec![])
                .await?;
        }
        output
            .wait_for_stdout("blobstore future dropped\n", GATE_TIMEOUT)
            .await?;
        assert!(!gate.provider_dropped.is_cancelled());
        let sibling: u64 = within(
            GATE_TIMEOUT,
            "a sibling while the cancelled mutation remains held",
            executor.invoke_and_await_typed(
                &component,
                &agent,
                "add_when_released",
                data_value!(Option::<PromiseId>::None, 7u64),
            ),
        )
        .await??;
        assert_eq!(sibling, 7);
        gate.release.add_permits(if fail_first { 2 } else { 1 });
        let completed: bool = executor
            .invoke_and_await_typed_with_key(
                &component,
                &agent,
                &key,
                "drop_pending_blob_call",
                args,
            )
            .await?;
        assert!(
            !completed,
            "the guest did not observe the retained mutation result"
        );
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let attempts = if fail_first { 2 } else { 1 };
        assert_eq!(gate.calls.load(Ordering::SeqCst), attempts);
        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let interface = if matches!(
            operation,
            "clear" | "delete_object" | "delete_objects" | "write_data"
        ) {
            "container"
        } else {
            "blobstore"
        };
        let invocations = entries.method_starts("drop_pending_blob_call");
        assert_eq!(invocations.len(), 1);
        let starts = entries
            .starts_of(&format!("blobstore::{interface}::{operation}"))
            .into_iter()
            .filter(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Start(start)
                if start.invocation_id.is_some_and(|id| id.anchor == invocations[0].oplog_index))
            })
            .collect::<Vec<_>>();
        assert_eq!(
            starts.len(),
            if operation == "write_data" && during_start {
                2
            } else {
                1
            }
        );
        let original = if operation == "write_data" {
            let mut snapshots = starts
                .iter()
                .map(|entry| {
                    let PublicOplogEntry::Start(start) = &entry.entry else {
                        unreachable!()
                    };
                    HostRequestBlobStoreWriteData::from_value(
                        start.request.as_ref().expect("write request").value(),
                    )
                    .expect("valid write request")
                })
                .map(|request| (request.object, request.length))
                .collect::<Vec<_>>();
            snapshots.sort();
            let expected = if during_start {
                vec![
                    ("suffix-object".to_string(), 9),
                    ("written-object".to_string(), 7),
                ]
            } else {
                vec![("written-object".to_string(), 7)]
            };
            assert_eq!(snapshots, expected);
            starts
                .iter()
                .find(|entry| {
                    let PublicOplogEntry::Start(start) = &entry.entry else {
                        unreachable!()
                    };
                    HostRequestBlobStoreWriteData::from_value(
                        start.request.as_ref().expect("write request").value(),
                    )
                    .expect("valid write request")
                    .object
                        == "written-object"
                })
                .expect("original snapshot write")
        } else {
            &starts[0]
        };
        let call = entries.call(original.oplog_index);
        assert_eq!(call.ends.len(), 1);
        assert_eq!(call.discards.len(), 1);
        assert!(call.cancellations.is_empty());
        assert!(call.deliveries.is_empty());
        assert!(call.ends[0].oplog_index < call.discards[0].oplog_index);
        OplogShape::of(&entries).assert_settled();

        let executor = executor.restart(Teardown::Drop).await?;
        let total: u64 = executor
            .invoke_and_await_typed(&component, &agent, "total", data_value!())
            .await?;
        assert_eq!(total, 7);
        assert_eq!(
            gate.calls.load(Ordering::SeqCst),
            attempts,
            "discarded completed replay does not create again"
        );
        let exists: bool = executor
            .invoke_and_await_typed(
                &component,
                &agent,
                "blob_container_exists",
                data_value!("retained-container".to_string()),
            )
            .await?;
        assert_eq!(
            exists,
            operation != "delete_container",
            "guest cancellation must not abandon the retained storage effect"
        );
        if operation == "write_data" {
            assert!(
                executor
                    .invoke_and_await_typed::<bool>(
                        &component,
                        &agent,
                        "blob_check_object",
                        data_value!(
                            "retained-container".to_string(),
                            "written-object".to_string()
                        ),
                    )
                    .await?
            );
        }
        if matches!(operation, "clear" | "delete_objects") {
            assert!(
                executor
                    .invoke_and_await_typed::<bool>(
                        &component,
                        &agent,
                        "blob_is_empty",
                        data_value!("retained-container".to_string())
                    )
                    .await?
            );
        }
        if operation == "delete_object" {
            for (object, expected) in [("present-object", false), ("second-object", true)] {
                let exists: bool = executor
                    .invoke_and_await_typed(
                        &component,
                        &agent,
                        "blob_has_object",
                        data_value!("retained-container".to_string(), object.to_string()),
                    )
                    .await?;
                assert_eq!(exists, expected);
            }
        }
        if matches!(operation, "copy_object" | "move_object") {
            assert!(
                executor
                    .invoke_and_await_typed::<bool>(
                        &component,
                        &agent,
                        "blob_check_object",
                        data_value!(
                            "retained-container-target".to_string(),
                            "second-object".to_string()
                        ),
                    )
                    .await?
            );
            let remains: bool = executor
                .invoke_and_await_typed(
                    &component,
                    &agent,
                    "blob_has_object",
                    data_value!(
                        "retained-container".to_string(),
                        "present-object".to_string()
                    ),
                )
                .await?;
            assert_eq!(remains, operation == "copy_object");
        }
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let replayed_starts = entries
            .starts_of(&format!("blobstore::{interface}::{operation}"))
            .into_iter()
            .filter(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Start(start)
                if start.invocation_id.is_some_and(|id| id.anchor == invocations[0].oplog_index))
            })
            .map(|entry| entry.oplog_index)
            .collect::<Vec<_>>();
        assert_eq!(
            replayed_starts,
            starts
                .iter()
                .map(|entry| entry.oplog_index)
                .collect::<Vec<_>>()
        );
        OplogShape::of(&entries).assert_settled();
    }
    Ok(())
}

rust_guest_test!(
    a_cancelled_blobstore_create_container_retains_initiation_retries_and_completion,
    a_cancelled_blobstore_mutation_retains_initiation_retries_and_completion("create_container")
);
rust_guest_test!(
    a_cancelled_blobstore_delete_container_retains_initiation_retries_and_completion,
    a_cancelled_blobstore_mutation_retains_initiation_retries_and_completion("delete_container")
);
rust_guest_test!(
    a_cancelled_blobstore_copy_object_retains_initiation_retries_and_completion,
    a_cancelled_blobstore_mutation_retains_initiation_retries_and_completion("copy_object")
);
rust_guest_test!(
    a_cancelled_blobstore_move_object_retains_initiation_retries_and_completion,
    a_cancelled_blobstore_mutation_retains_initiation_retries_and_completion("move_object")
);
rust_guest_test!(
    a_cancelled_blobstore_clear_retains_initiation_retries_and_completion,
    a_cancelled_blobstore_mutation_retains_initiation_retries_and_completion("clear")
);
rust_guest_test!(
    a_cancelled_blobstore_delete_object_retains_initiation_retries_and_completion,
    a_cancelled_blobstore_mutation_retains_initiation_retries_and_completion("delete_object")
);
rust_guest_test!(
    a_cancelled_blobstore_delete_objects_retains_initiation_retries_and_completion,
    a_cancelled_blobstore_mutation_retains_initiation_retries_and_completion("delete_objects")
);
rust_guest_test!(
    a_cancelled_blobstore_write_data_retains_initiation_retries_and_completion,
    a_cancelled_blobstore_mutation_retains_initiation_retries_and_completion("write_data")
);

async fn an_incomplete_blobstore_call_repairs_its_original_start(
    operation: &'static str,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_sdk_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let method = format!(
        "blob_{}",
        if operation == "move_object_after_effect" {
            "move_object"
        } else {
            operation
        }
    );
    let function = match operation {
        "create_container" => "blobstore::blobstore::create_container",
        "delete_container" => "blobstore::blobstore::delete_container",
        "copy_object" => "blobstore::blobstore::copy_object",
        "move_object" | "move_object_after_effect" => "blobstore::blobstore::move_object",
        "clear" => "blobstore::container::clear",
        "delete_object" => "blobstore::container::delete_object",
        "delete_objects" => "blobstore::container::delete_objects",
        "write_data" => "blobstore::container::write_data",
        "container_exists" => "blobstore::blobstore::container_exists",
        "get_data" => "blobstore::container::get_data",
        "list_objects" => "blobstore::container::list_object",
        _ => unreachable!(),
    };
    let gate = Arc::new(GatedBlobProvider {
        entered: Notify::new(),
        release: Semaphore::new(0),
        calls: AtomicUsize::new(0),
        provider_dropped: CancellationToken::new(),
        fail_first: false,
        operation,
        enabled: AtomicBool::new(matches!(operation, "container_exists" | "create_container")),
    });
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_blob_storage: Some(gate.clone().wrap_blob_storage()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let key = IdempotencyKey::fresh();
    if !matches!(operation, "container_exists" | "create_container") {
        executor
            .invoke_and_await_typed::<()>(
                &component,
                &agent,
                "blob_prepare_container",
                data_value!("incomplete-container".to_string()),
            )
            .await?;
        if matches!(
            operation,
            "copy_object" | "move_object" | "move_object_after_effect"
        ) {
            executor
                .invoke_and_await_typed::<()>(
                    &component,
                    &agent,
                    "blob_prepare_container",
                    data_value!("incomplete-container-target".to_string()),
                )
                .await?;
        }
        gate.enabled.store(true, Ordering::SeqCst);
    }
    let args = if operation == "get_data" {
        data_value!(
            "incomplete-container".to_string(),
            "present-object".to_string()
        )
    } else {
        data_value!("incomplete-container".to_string())
    };
    executor
        .invoke_agent_with_key(&component, &agent, &key, &method, args.clone())
        .await?;
    within(
        GATE_TIMEOUT,
        "the first blobstore provider entry",
        gate.entered.notified(),
    )
    .await?;
    if operation == "move_object_after_effect" {
        let remains: bool = within(
            GATE_TIMEOUT,
            "the source to be absent before move repair",
            executor.invoke_and_await_typed(
                &component,
                &agent,
                "blob_has_object",
                data_value!(
                    "incomplete-container".to_string(),
                    "present-object".to_string()
                ),
            ),
        )
        .await??;
        assert!(!remains);
    }
    executor.commit_oplog(&worker.agent_id).await?;
    let before = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let invocations = before.method_starts(&method);
    assert_eq!(invocations.len(), 1);
    let invocation = invocations[0].oplog_index;
    let starts = before
        .starts_of(function)
        .into_iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(start)
                if start.invocation_id.is_some_and(|id| id.anchor == invocation))
        })
        .collect::<Vec<_>>();
    assert_eq!(starts.len(), 1);
    let start = starts[0].oplog_index;
    assert_eq!(before.call(start).terminal_count(), 0);

    let executor = executor.restart(Teardown::Drop).await?;
    // An entered mutation outlives the old Store too; release its original provider and
    // the repaired attempt. Reads dispose of the original provider at Store teardown.
    gate.release.add_permits(
        if matches!(
            operation,
            "create_container"
                | "delete_container"
                | "copy_object"
                | "move_object"
                | "move_object_after_effect"
                | "clear"
                | "delete_object"
                | "delete_objects"
                | "write_data"
        ) {
            2
        } else {
            1
        },
    );
    let exists: bool = within(
        GATE_TIMEOUT,
        "the repaired blobstore read",
        executor.invoke_and_await_typed_with_key(&component, &agent, &key, &method, args),
    )
    .await??;
    if operation != "move_object" {
        assert_eq!(
            exists,
            !matches!(operation, "container_exists" | "move_object_after_effect")
        );
    }
    assert_eq!(gate.calls.load(Ordering::SeqCst), 2);
    if operation == "write_data" {
        assert!(
            executor
                .invoke_and_await_typed::<bool>(
                    &component,
                    &agent,
                    "blob_check_object",
                    data_value!(
                        "incomplete-container".to_string(),
                        "written-object".to_string()
                    ),
                )
                .await?
        );
    }
    if matches!(operation, "clear" | "delete_objects") {
        assert!(
            executor
                .invoke_and_await_typed::<bool>(
                    &component,
                    &agent,
                    "blob_is_empty",
                    data_value!("incomplete-container".to_string())
                )
                .await?
        );
    }
    if operation == "delete_object" {
        for (object, expected) in [("present-object", false), ("second-object", true)] {
            let exists: bool = executor
                .invoke_and_await_typed(
                    &component,
                    &agent,
                    "blob_has_object",
                    data_value!("incomplete-container".to_string(), object.to_string()),
                )
                .await?;
            assert_eq!(exists, expected);
        }
    }
    if matches!(
        operation,
        "copy_object" | "move_object" | "move_object_after_effect"
    ) {
        assert!(
            executor
                .invoke_and_await_typed::<bool>(
                    &component,
                    &agent,
                    "blob_check_object",
                    data_value!(
                        "incomplete-container-target".to_string(),
                        "second-object".to_string()
                    ),
                )
                .await?
        );
        let remains: bool = executor
            .invoke_and_await_typed(
                &component,
                &agent,
                "blob_has_object",
                data_value!(
                    "incomplete-container".to_string(),
                    "present-object".to_string()
                ),
            )
            .await?;
        assert_eq!(remains, operation == "copy_object");
    }
    executor
        .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let starts = entries
        .starts_of(function)
        .into_iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(start)
                if start.invocation_id.is_some_and(|id| id.anchor == invocation))
        })
        .collect::<Vec<_>>();
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].oplog_index, start);
    let call = entries.call(start);
    assert_eq!(call.ends.len(), 1);
    assert_eq!(call.deliveries.len(), 1);
    assert!(call.cancellations.is_empty());
    OplogShape::of(&entries).assert_settled();
    let executor = executor.restart(Teardown::Drop).await?;
    let total: u64 = executor
        .invoke_and_await_typed(&component, &agent, "total", data_value!())
        .await?;
    assert_eq!(total, 0);
    assert_eq!(
        gate.calls.load(Ordering::SeqCst),
        2,
        "completed repaired calls must not attempt storage again"
    );
    Ok(())
}

rust_guest_test!(
    an_incomplete_blobstore_create_container_repairs_its_original_start,
    an_incomplete_blobstore_call_repairs_its_original_start("create_container")
);
rust_guest_test!(
    an_incomplete_blobstore_delete_container_repairs_its_original_start,
    an_incomplete_blobstore_call_repairs_its_original_start("delete_container")
);
rust_guest_test!(
    an_incomplete_blobstore_copy_object_repairs_its_original_start,
    an_incomplete_blobstore_call_repairs_its_original_start("copy_object")
);
rust_guest_test!(
    an_incomplete_blobstore_move_object_repairs_its_original_start,
    an_incomplete_blobstore_call_repairs_its_original_start("move_object")
);
rust_guest_test!(
    an_incomplete_blobstore_move_object_after_effect_repairs_its_original_start,
    an_incomplete_blobstore_call_repairs_its_original_start("move_object_after_effect")
);
rust_guest_test!(
    an_incomplete_blobstore_clear_repairs_its_original_start,
    an_incomplete_blobstore_call_repairs_its_original_start("clear")
);
rust_guest_test!(
    an_incomplete_blobstore_delete_object_repairs_its_original_start,
    an_incomplete_blobstore_call_repairs_its_original_start("delete_object")
);
rust_guest_test!(
    an_incomplete_blobstore_delete_objects_repairs_its_original_start,
    an_incomplete_blobstore_call_repairs_its_original_start("delete_objects")
);
rust_guest_test!(
    an_incomplete_blobstore_write_data_repairs_its_original_start,
    an_incomplete_blobstore_call_repairs_its_original_start("write_data")
);
rust_guest_test!(
    an_incomplete_blobstore_container_exists_repairs_its_original_start,
    an_incomplete_blobstore_call_repairs_its_original_start("container_exists")
);
rust_guest_test!(
    an_incomplete_blobstore_get_data_repairs_its_original_start,
    an_incomplete_blobstore_call_repairs_its_original_start("get_data")
);
rust_guest_test!(
    an_incomplete_blobstore_list_objects_repairs_its_original_start,
    an_incomplete_blobstore_call_repairs_its_original_start("list_objects")
);

struct FixedQuotaPeer {
    initial: Mutex<Option<QuotaLease>>,
    demand: mpsc::UnboundedSender<BatchRenewalEntry>,
}

#[async_trait]
impl ShardManager for FixedQuotaPeer {
    async fn get_live_shard_epoch(
        &self,
        _: ShardId,
    ) -> Result<Option<ShardEpoch>, ShardManagerError> {
        unreachable!("only quota calls use this peer")
    }

    async fn get_routing_table(&self) -> Result<RoutingTable, ShardManagerError> {
        unreachable!("only quota calls use this peer")
    }

    async fn register(
        &self,
        _: ExecutorEndpoint,
        _: Option<String>,
        _: Uuid,
    ) -> Result<ShardRegistration, ShardManagerError> {
        unreachable!("only quota calls use this peer")
    }

    async fn renew_shard_lease(
        &self,
        _: Uuid,
        _: BTreeMap<ShardId, ShardEpoch>,
    ) -> Result<ShardLease, ShardLeaseError> {
        unreachable!("only quota calls use this peer")
    }

    async fn deregister(
        &self,
        _: Uuid,
        _: BTreeMap<ShardId, ShardEpoch>,
    ) -> Result<(), ShardLeaseError> {
        unreachable!("only quota calls use this peer")
    }

    async fn acquire_quota_lease(
        &self,
        _: EnvironmentId,
        _: ResourceName,
        _: ExecutorEndpoint,
    ) -> Result<QuotaLease, QuotaError> {
        Ok(self
            .initial
            .lock()
            .unwrap()
            .take()
            .expect("one initial lease"))
    }

    async fn renew_quota_lease(
        &self,
        _: ResourceDefinitionId,
        _: ExecutorEndpoint,
        _: u64,
        _: u64,
        _: Vec<PendingReservation>,
    ) -> Result<QuotaLease, QuotaError> {
        unreachable!("demand renewal uses the batch RPC")
    }

    async fn batch_renew_quota_leases(
        &self,
        _: ExecutorEndpoint,
        renewals: Vec<BatchRenewalEntry>,
    ) -> Result<Vec<Result<QuotaLease, QuotaError>>, ShardManagerError> {
        assert_eq!(renewals.len(), 1);
        self.demand
            .send(renewals.into_iter().next().unwrap())
            .unwrap();
        Ok(vec![Err(QuotaError::InternalServerError(
            "no capacity added by demand renewal".to_string(),
        ))])
    }

    async fn release_quota_lease(
        &self,
        _: ResourceDefinitionId,
        _: ExecutorEndpoint,
        _: u64,
        _: u64,
    ) -> Result<(), QuotaError> {
        Ok(())
    }
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_waiting_quota_reserve_does_not_block_sibling_invocations(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_quota_overlap(last_unique_id, deps, agent_sdk_rust, false).await
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_waiting_quota_reserve_does_not_block_a_refund_on_the_same_token(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_quota_overlap(last_unique_id, deps, agent_sdk_rust, true).await
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn quota_local_transfers_and_split_merge_reconstruct(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    for (method, source) in [
        ("split_and_merge_quota", None),
        ("local_quota_transfers", None),
        (
            "local_quota_transfers",
            Some("reused-quota-result".to_string()),
        ),
    ] {
        let args = if method == "local_quota_transfers" {
            data_value!(source.clone())
        } else {
            data_value!()
        };
        let result = executor
            .invoke_and_await_agent(&component, &agent, method, args)
            .await?;
        let tokens = match result.value() {
            Some(SchemaValue::Tuple { elements }) | Some(SchemaValue::List { elements }) => {
                elements
            }
            other => anyhow::bail!("expected quota tokens, got {other:?}"),
        };
        let tokens = tokens
            .iter()
            .map(|token| match token {
                SchemaValue::QuotaToken(token) => Ok(token),
                other => anyhow::bail!("expected a quota token, got {other:?}"),
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        if method == "split_and_merge_quota" {
            assert_eq!(
                tokens
                    .iter()
                    .map(|token| token.expected_use)
                    .collect::<Vec<_>>(),
                vec![63, 19, 7]
            );
        } else {
            assert_eq!(tokens.len(), 2);
            let expected_use = if source.is_some() { 63 } else { 13 };
            assert_eq!(tokens[0].expected_use, expected_use);
            assert_eq!(tokens[1].expected_use, expected_use);
            assert!(tokens[0].transfer_id.is_some());
            assert_ne!(tokens[0].transfer_id, tokens[1].transfer_id);
        }
        executor.simulated_crash(&worker).await?;
        let _: PromiseId = executor
            .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
            .await?;
    }
    Ok(())
}

pub(crate) fn one_unit_quota() -> (
    Arc<GrpcQuotaService>,
    mpsc::UnboundedReceiver<BatchRenewalEntry>,
    ResourceDefinitionId,
) {
    bounded_quota(1)
}

fn bounded_quota(
    allocation: u64,
) -> (
    Arc<GrpcQuotaService>,
    mpsc::UnboundedReceiver<BatchRenewalEntry>,
    ResourceDefinitionId,
) {
    let resource_definition_id = ResourceDefinitionId::new();
    let epoch = LeaseEpoch(1);
    let (demand_tx, demand_rx) = mpsc::unbounded_channel();
    let quota = GrpcQuotaService::new(
        Arc::new(FixedQuotaPeer {
            initial: Mutex::new(Some(QuotaLease::Bounded {
                resource_definition_id,
                pod: Pod {
                    ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
                    port: 9093,
                },
                epoch,
                allocation,
                expires_at: Instant::now() + Duration::from_secs(300),
                resource_limit: ResourceLimit::Concurrency(ResourceConcurrencyLimit {
                    value: allocation,
                }),
                enforcement_action: EnforcementAction::Throttle,
                total_available_amount: allocation,
            })),
            demand: demand_tx,
        }),
        ExecutorEndpoint::without_advertised_ip(9093),
        // The periodic renewal pass never runs during a test, so only demand renews the lease.
        QuotaServiceConfig {
            inline_wait_threshold: GATE_TIMEOUT,
            renewal_interval: Duration::from_secs(24 * 60 * 60),
            ..Default::default()
        },
        CancellationToken::new(),
    );
    (quota, demand_rx, resource_definition_id)
}

struct GatedQuotaCommit {
    inner: Arc<GrpcQuotaService>,
    gate: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
}

#[async_trait]
impl QuotaService for GatedQuotaCommit {
    async fn acquire(
        &self,
        environment_id: EnvironmentId,
        resource_name: ResourceName,
        expected_use: u64,
        previous_credit: i64,
        previous_credit_at: Option<jiff::Timestamp>,
    ) -> LeaseInterest {
        self.inner
            .acquire(
                environment_id,
                resource_name,
                expected_use,
                previous_credit,
                previous_credit_at,
            )
            .await
    }

    async fn reserve_grant(&self, interest: LeaseInterest, amount: u64) -> QuotaAllocation {
        self.inner.reserve_grant(interest, amount).await
    }

    async fn prepare_commit(
        &self,
        interest: LeaseInterest,
        reservation: Reservation,
        used: u64,
    ) -> QuotaSettlement {
        let gate = self.gate.lock().unwrap().take();
        if let Some((entered, release)) = gate {
            entered.send(()).unwrap();
            let _ = release.await;
        }
        self.inner.prepare_commit(interest, reservation, used).await
    }
}

#[test]
#[timeout("120s")]
async fn a_prepared_quota_commit_does_not_deadlock_a_synchronous_split(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let (quota, _demand, _) = bounded_quota(2);
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            quota_service: Some(Arc::new(GatedQuotaCommit {
                inner: quota,
                gate: Mutex::new(Some((entered_tx, release_rx))),
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, guest)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let commit_key = IdempotencyKey::fresh();
    let args = data_value!("split-during-quota-commit".to_string());
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &commit_key,
            "commit_shared_quota",
            args.clone(),
        )
        .await?;
    within(
        GATE_TIMEOUT,
        "commit preparation under the token gate",
        entered_rx,
    )
    .await??;
    let split_key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &split_key,
            "split_shared_quota",
            data_value!(),
        )
        .await?;
    poll_until(
        GATE_TIMEOUT,
        POLL_INTERVAL,
        "the synchronous split Start",
        || async {
            executor.commit_oplog(&worker.agent_id).await?;
            let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            Ok(
                if entries.iter().any(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::Start(start)
            if start.function_name == "golem::quota::quota-token::split")
                }) {
                    Ok(())
                } else {
                    Err("split has not acquired the Store".to_string())
                },
            )
        },
    )
    .await?;
    release_tx.send(()).unwrap();
    let _: () = within(
        GATE_TIMEOUT,
        "the commit after preparation",
        executor.invoke_and_await_typed_with_key(
            &component,
            &agent,
            &commit_key,
            "commit_shared_quota",
            args,
        ),
    )
    .await??;
    let split: bool = within(
        GATE_TIMEOUT,
        "the synchronous split sibling",
        executor.invoke_and_await_typed_with_key(
            &component,
            &agent,
            &split_key,
            "split_shared_quota",
            data_value!(),
        ),
    )
    .await??;
    assert!(split);
    executor
        .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    executor.simulated_crash(&worker).await?;
    let _: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;
    Ok(())
}

#[test]
#[timeout("120s")]
async fn cancelling_quota_commit_refunds_only_after_terminal_acceptance(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for accepted in [false, true] {
        let context = TestContext::new(last_unique_id);
        let (quota, mut demand, _) = bounded_quota(2);
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let service: Arc<dyn QuotaService> = if accepted {
            quota.clone()
        } else {
            Arc::new(GatedQuotaCommit {
                inner: quota.clone(),
                gate: Mutex::new(Some((entered_tx, release_rx))),
            })
        };
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                quota_service: Some(service),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        let cancel: PromiseId = executor
            .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
            .await?;
        let mut output = executor.make_worker_log_event_stream(&worker).await?;
        let (entered, release) = if accepted {
            executor.gate_next_oplog_function_end(
                &worker.agent_id,
                HostFunctionName::GolemQuotaReservationCommit,
                false,
            )
        } else {
            (entered_rx, release_tx)
        };
        let resource = ResourceName("cancelled-quota-commit".into());
        let mut probe = quota
            .acquire(component.environment_id, resource.clone(), 2, 0, None)
            .await;
        let key = IdempotencyKey::fresh();
        let args = data_value!(resource.0, cancel.clone());
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                &key,
                "drop_pending_quota_commit",
                args.clone(),
            )
            .await?;
        within(GATE_TIMEOUT, "the pending commit", entered).await??;
        let sibling: u64 = within(
            GATE_TIMEOUT,
            "a sibling while commit waits",
            executor.invoke_and_await_typed(
                &component,
                &agent,
                "add_when_released",
                data_value!(None::<PromiseId>, 7u64),
            ),
        )
        .await??;
        assert_eq!(sibling, 7);
        executor
            .complete_promise(&component.environment_id, &cancel, vec![])
            .await?;
        output
            .wait_for_stdout("quota commit future and token dropped\n", GATE_TIMEOUT)
            .await?;
        let _ = release.send(());
        let completed: bool = executor
            .invoke_and_await_typed_with_key(
                &component,
                &agent,
                &key,
                "drop_pending_quota_commit",
                args,
            )
            .await?;
        assert!(!completed);
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let start = entries
            .iter()
            .find(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Start(start)
            if start.function_name == "golem::quota::reservation::commit")
            })
            .expect("commit Start")
            .oplog_index;
        let call = entries.call(start);
        if accepted {
            assert_eq!(call.ends.len(), 1);
            assert_eq!(call.discards.len(), 1);
            assert!(call.cancellations.is_empty());
            assert!(call.deliveries.is_empty());
            assert!(call.ends[0].oplog_index < call.discards[0].oplog_index);
            let ReserveResult::Ok(reservation) = within(
                GATE_TIMEOUT,
                "the single refunded unit",
                quota.try_reserve(&mut probe, 1),
            )
            .await?
            else {
                anyhow::bail!("accepted commit lost its refund");
            };
            quota.commit(&mut probe, reservation, 1).await;
        } else {
            assert!(call.ends.is_empty());
            assert_eq!(call.cancellations.len(), 1);
            assert!(call.discards.is_empty());
            assert!(call.deliveries.is_empty());
        }
        within(GATE_TIMEOUT, "no uncommitted or duplicate refund", async {
            tokio::select! {
                result = quota.try_reserve(&mut probe, 1) => anyhow::bail!("unexpected capacity: {result:?}"),
                pending = demand.recv() => {
                    assert_eq!(pending.expect("the probe requests capacity").pending_reservations[0].amount, 1);
                    Ok(())
                }
            }
        }).await??;
        executor.simulated_crash(&worker).await?;
        let _: PromiseId = executor
            .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
            .await?;
        assert!(
            demand.try_recv().is_err(),
            "reconstruction must not repeat quota effects"
        );
    }
    Ok(())
}

#[test]
#[timeout("120s")]
async fn a_refused_quota_commit_end_publishes_only_the_repaired_refund(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let (quota, mut demand, _) = bounded_quota(2);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            quota_service: Some(quota.clone()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, guest)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let resource = ResourceName("refused-quota-commit".into());
    let mut probe = quota
        .acquire(component.environment_id, resource.clone(), 2, 0, None)
        .await;
    let (entered, release) = executor.gate_next_oplog_function_end(
        &worker.agent_id,
        HostFunctionName::GolemQuotaReservationCommit,
        true,
    );
    let invocation = executor.spawn_invoke_and_await(
        &component,
        &agent,
        "commit_quota",
        data_value!(resource.0, 2u64, 1u64),
    );
    within(GATE_TIMEOUT, "the refused commit End", entered).await??;
    release.send(()).unwrap();
    within(SETTLE_TIMEOUT, "the repaired commit", invocation).await???;
    let ReserveResult::Ok(refunded) = within(
        GATE_TIMEOUT,
        "one repaired refund",
        quota.try_reserve(&mut probe, 1),
    )
    .await?
    else {
        anyhow::bail!("the repaired commit lost its refund");
    };
    quota.commit(&mut probe, refunded, 1).await;
    within(GATE_TIMEOUT, "no second refund from the refused End", async {
        tokio::select! {
            result = quota.try_reserve(&mut probe, 1) => anyhow::bail!("duplicate refund: {result:?}"),
            pending = demand.recv() => {
                assert_eq!(pending.expect("probe demand").pending_reservations[0].amount, 1);
                Ok(())
            }
        }
    }).await??;
    let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let start = entries
        .iter()
        .find(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(start)
        if start.function_name == "golem::quota::reservation::commit")
        })
        .expect("commit Start")
        .oplog_index;
    assert_eq!(entries.call(start).ends.len(), 1);
    assert_eq!(entries.call(start).deliveries.len(), 1);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn a_persisted_quota_commit_reconstructs_before_guest_delivery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let (quota, mut demand, _) = bounded_quota(2);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            quota_service: Some(quota.clone()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, guest)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let resource = ResourceName("persisted-quota-commit".into());
    let mut probe = quota
        .acquire(component.environment_id, resource.clone(), 2, 0, None)
        .await;
    let mut gate = executor.gate_next_call_end(&worker.agent_id, true).await;
    let key = IdempotencyKey::fresh();
    let args = data_value!(resource.0, 2u64, 1u64);
    executor
        .invoke_agent_with_key(&component, &agent, &key, "commit_quota", args.clone())
        .await?;
    loop {
        within(GATE_TIMEOUT, "the next persisted End", gate.entered()).await?;
        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        if entries.iter().any(|entry| {
            entry.oplog_index == gate.start_index()
                && matches!(&entry.entry, PublicOplogEntry::Start(start)
                if start.function_name == "golem::quota::reservation::commit")
        }) {
            assert_eq!(entries.call(gate.start_index()).ends.len(), 1);
            assert!(entries.call(gate.start_index()).deliveries.is_empty());
            break;
        }
        let next = executor.gate_next_call_end(&worker.agent_id, true).await;
        drop(std::mem::replace(&mut gate, next));
    }
    let start = gate.start_index();
    let executor = executor.crash_at_gate(gate).await?;
    within(
        SETTLE_TIMEOUT,
        "the reconstructed commit",
        executor.invoke_and_await_agent_with_key(&component, &agent, &key, "commit_quota", args),
    )
    .await??;
    let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(entries.call(start).ends.len(), 1);
    assert_eq!(entries.call(start).deliveries.len(), 1);
    let ReserveResult::Ok(refunded) = within(
        GATE_TIMEOUT,
        "the persisted refund",
        quota.try_reserve(&mut probe, 1),
    )
    .await?
    else {
        anyhow::bail!("the persisted refund was lost");
    };
    quota.commit(&mut probe, refunded, 1).await;
    within(GATE_TIMEOUT, "no duplicate refund after reconstruction", async {
        tokio::select! {
            result = quota.try_reserve(&mut probe, 1) => anyhow::bail!("duplicate refund: {result:?}"),
            pending = demand.recv() => {
                assert_eq!(pending.expect("probe demand").pending_reservations[0].amount, 1);
                Ok(())
            }
        }
    }).await??;
    Ok(())
}

/// A reservation keeps the token that funded it: the guest drops the token before it commits, and
/// the commit still settles, live and when the executor crashes after the commit End persisted and
/// before the guest received the result.
#[test]
#[timeout("120s")]
async fn a_reservation_commits_after_the_guest_drops_its_token(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for crashes_before_delivery in [false, true] {
        let context = TestContext::new(last_unique_id);
        let (quota, _, _) = bounded_quota(2);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                quota_service: Some(quota.clone()),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        let resource = ResourceName("commit-after-token-drop".into());
        let mut probe = quota
            .acquire(component.environment_id, resource.clone(), 2, 0, None)
            .await;
        let key = IdempotencyKey::fresh();
        let method = "commit_quota_after_dropping_its_token";
        let args = data_value!(resource.0, 2u64, 1u64);
        let executor = if crashes_before_delivery {
            let mut gate = executor.gate_next_call_end(&worker.agent_id, true).await;
            executor
                .invoke_agent_with_key(&component, &agent, &key, method, args.clone())
                .await?;
            loop {
                within(GATE_TIMEOUT, "the next persisted End", gate.entered()).await?;
                let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                if entries.iter().any(|entry| {
                    entry.oplog_index == gate.start_index()
                        && matches!(&entry.entry, PublicOplogEntry::Start(start)
                        if start.function_name == "golem::quota::reservation::commit")
                }) {
                    break;
                }
                let next = executor.gate_next_call_end(&worker.agent_id, true).await;
                drop(std::mem::replace(&mut gate, next));
            }
            executor.crash_at_gate(gate).await?
        } else {
            executor
        };
        within(
            SETTLE_TIMEOUT,
            "the commit of a reservation whose token dropped",
            executor.invoke_and_await_agent_with_key(&component, &agent, &key, method, args),
        )
        .await??;

        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let start = entries
            .iter()
            .find(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Start(start)
                    if start.function_name == "golem::quota::reservation::commit")
            })
            .expect("commit Start")
            .oplog_index;
        assert_eq!(entries.call(start).ends.len(), 1);
        assert_eq!(entries.call(start).deliveries.len(), 1);
        let ReserveResult::Ok(refunded) = within(
            GATE_TIMEOUT,
            "the refund of the unused unit",
            quota.try_reserve(&mut probe, 1),
        )
        .await?
        else {
            anyhow::bail!(
                "the commit after the token drop lost its refund (crash: {crashes_before_delivery})"
            );
        };
        quota.commit(&mut probe, refunded, 1).await;
    }
    Ok(())
}

#[test]
#[timeout("120s")]
async fn dropping_a_quota_reserve_refunds_only_before_publication(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for during_publication in [false, true] {
        let context = TestContext::new(last_unique_id);
        let (quota, mut demand, _) = one_unit_quota();
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                quota_service: Some(quota.clone()),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        let cancel: PromiseId = executor
            .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
            .await?;
        let mut output = executor.make_worker_log_event_stream(&worker).await?;
        let resource = ResourceName("cancelled-quota-reserve".into());
        let mut holder = quota
            .acquire(component.environment_id, resource.clone(), 1, 0, None)
            .await;
        let held = if during_publication {
            None
        } else {
            match quota.try_reserve(&mut holder, 1).await {
                ReserveResult::Ok(reservation) => Some(reservation),
                _ => anyhow::bail!("the capacity holder could not reserve"),
            }
        };
        let gate = during_publication.then(|| {
            executor.gate_next_oplog_function_end(
                &worker.agent_id,
                HostFunctionName::GolemQuotaTokenReserve,
                false,
            )
        });
        let key = IdempotencyKey::fresh();
        let args = data_value!(resource.0.clone(), cancel.clone());
        executor
            .invoke_agent_with_key(&component, &agent, &key, "drop_pending_quota", args.clone())
            .await?;
        let release = match gate {
            Some((entered, release)) => {
                within(GATE_TIMEOUT, "the granted reserve's End receipt", entered).await??;
                Some(release)
            }
            None => {
                within(GATE_TIMEOUT, "the queued reserve's demand", demand.recv())
                    .await?
                    .expect("the reserve must wait for capacity");
                None
            }
        };
        executor
            .complete_promise(&component.environment_id, &cancel, vec![])
            .await?;
        output
            .wait_for_stdout("quota reserve future dropped\n", GATE_TIMEOUT)
            .await?;
        if let Some(release) = release {
            release.send(()).unwrap();
        }
        let reserved: bool = within(
            GATE_TIMEOUT,
            "the guest to drop its pending reserve",
            executor.invoke_and_await_typed_with_key(
                &component,
                &agent,
                &key,
                "drop_pending_quota",
                args,
            ),
        )
        .await??;
        assert!(!reserved, "the guest must not observe the grant");
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        if let Some(held) = held {
            quota.commit(&mut holder, held, 0).await;
        }
        if during_publication {
            let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            let start = entries
                .iter()
                .find(|entry| {
                    matches!(&entry.entry,
                PublicOplogEntry::Start(start)
                    if start.function_name == "golem::quota::quota-token::reserve")
                })
                .expect("the cancelled reserve has a Start")
                .oplog_index;
            let call = entries.call(start);
            assert_eq!(call.ends.len(), 1);
            assert!(call.cancellations.is_empty());
            assert!(call.deliveries.is_empty());
            assert_eq!(call.discards.len(), 1);
            assert!(call.ends[0].oplog_index < call.discards[0].oplog_index);
            within(
                GATE_TIMEOUT,
                "the consumed grant to remain unavailable",
                async {
                    tokio::select! {
                        result = quota.try_reserve(&mut holder, 1) => {
                            anyhow::bail!("discard refunded a persisted reservation: {result:?}")
                        }
                        pending = demand.recv() => {
                            let pending = pending.expect("the probe must request capacity");
                            assert_eq!(pending.pending_reservations.len(), 1);
                            assert_eq!(pending.pending_reservations[0].amount, 1);
                            Ok(())
                        }
                    }
                },
            )
            .await??;
        } else {
            let granted = within(
                GATE_TIMEOUT,
                "the cancelled reserve's returned capacity",
                quota.try_reserve(&mut holder, 1),
            )
            .await?;
            let ReserveResult::Ok(reservation) = granted else {
                anyhow::bail!("cancellation leaked quota capacity");
            };
            quota.commit(&mut holder, reservation, 1).await;
        }
        executor.simulated_crash(&worker).await?;
        let _: PromiseId = executor
            .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
            .await?;
        assert!(
            demand.try_recv().is_err(),
            "no renewal replaces leaked capacity"
        );
    }
    Ok(())
}

#[test]
#[timeout("120s")]
async fn a_quota_grant_is_refunded_when_its_end_append_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let (quota, mut demand, _) = one_unit_quota();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            quota_service: Some(quota.clone()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, guest)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let resource = ResourceName("failed-quota-end".into());
    let holder_release: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;
    let mut output = executor.make_worker_log_event_stream(&worker).await?;
    let (entered, release) = executor.gate_next_oplog_function_end(
        &worker.agent_id,
        HostFunctionName::GolemQuotaTokenReserve,
        true,
    );
    let invocation = executor.spawn_invoke_and_await(
        &component,
        &agent,
        "hold_quota",
        data_value!(resource.0.clone(), holder_release.clone(), false),
    );
    within(GATE_TIMEOUT, "the reserve End before storage", entered).await??;
    release.send(()).unwrap();
    output
        .wait_for_stdout("quota holder reserved its unit\n", SETTLE_TIMEOUT)
        .await?;
    executor
        .complete_promise(&component.environment_id, &holder_release, vec![])
        .await?;
    within(SETTLE_TIMEOUT, "the repaired reserve writer", invocation).await???;
    let mut probe = quota
        .acquire(component.environment_id, resource, 1, 0, None)
        .await;
    let granted = within(
        GATE_TIMEOUT,
        "the unpublished grant's returned capacity",
        quota.try_reserve(&mut probe, 1),
    )
    .await?;
    let ReserveResult::Ok(reservation) = granted else {
        anyhow::bail!("the failed End leaked its provisional grant");
    };
    quota.commit(&mut probe, reservation, 1).await;
    assert!(
        demand.try_recv().is_err(),
        "no renewal supplied replacement capacity"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn a_persisted_quota_grant_reconstructs_before_guest_delivery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let (quota, mut demand, _) = one_unit_quota();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            quota_service: Some(quota.clone()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, guest)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let mut probe = quota
        .acquire(
            component.environment_id,
            ResourceName("persisted-quota-grant".into()),
            1,
            0,
            None,
        )
        .await;
    let mut gate = executor.gate_next_call_end(&worker.agent_id, true).await;
    let key = IdempotencyKey::fresh();
    let args = data_value!(Some("persisted-quota-grant".to_string()));
    executor
        .invoke_agent_with_key(&component, &agent, &key, "take_quota", args.clone())
        .await?;
    let before = loop {
        within(GATE_TIMEOUT, "the next stored call End", gate.entered()).await?;
        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        if entries.iter().any(|entry| {
            entry.oplog_index == gate.start_index()
                && matches!(&entry.entry, PublicOplogEntry::Start(start)
                    if start.function_name == "golem::quota::quota-token::reserve")
        }) {
            break entries;
        }
        let next = executor.gate_next_call_end(&worker.agent_id, true).await;
        drop(std::mem::replace(&mut gate, next));
    };
    let start = gate.start_index();
    assert_eq!(before.call(start).ends.len(), 1);
    assert!(!before.iter().any(|entry| matches!(&entry.entry,
        PublicOplogEntry::CompletionDelivered(marker) if marker.start_index == start)));
    let executor = executor.crash_at_gate(gate).await?;
    within(
        SETTLE_TIMEOUT,
        "the reconstructed grant to reach the guest",
        executor.invoke_and_await_agent_with_key(&component, &agent, &key, "take_quota", args),
    )
    .await??;
    let after = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(after.call(start).ends.len(), 1);
    assert_eq!(
        after
            .iter()
            .filter(|entry| matches!(&entry.entry,
        PublicOplogEntry::CompletionDelivered(marker) if marker.start_index == start))
            .count(),
        1
    );
    assert!(
        demand.try_recv().is_err(),
        "completed replay must not reserve capacity again"
    );
    within(GATE_TIMEOUT, "the persisted grant stays charged", async {
        tokio::select! {
            result = quota.try_reserve(&mut probe, 1) => anyhow::bail!("persisted grant was refunded: {result:?}"),
            pending = demand.recv() => {
                assert_eq!(pending.expect("probe demand").pending_reservations[0].amount, 1);
                Ok(())
            }
        }
    }).await??;
    Ok(())
}

#[test]
#[timeout("120s")]
async fn a_quota_reserve_publication_does_not_deadlock_a_typescript_split(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_ts")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let (quota, mut demand, _) = bounded_quota(2);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            quota_service: Some(quota.clone()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, guest)
        .store()
        .await?;
    let agent = agent_key!("TsOverlap", context.redis_prefix());
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let release: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "createRelease", data_value!())
        .await?;
    let resource = ResourceName("reserve-publication-split".into());
    let mut probe = quota
        .acquire(component.environment_id, resource.clone(), 3, 0, None)
        .await;
    let (entered, publish) = executor.gate_next_oplog_function_end(
        &worker.agent_id,
        HostFunctionName::GolemQuotaTokenReserve,
        false,
    );
    let key = IdempotencyKey::fresh();
    let args = data_value!(resource.0.clone(), release.clone());
    executor
        .invoke_agent_with_key(&component, &agent, &key, "overlapQuotaSplit", args.clone())
        .await?;
    within(
        GATE_TIMEOUT,
        "reserve publication under the token gate",
        entered,
    )
    .await??;
    executor
        .complete_promise(&component.environment_id, &release, b"[]".to_vec())
        .await?;
    poll_until(
        GATE_TIMEOUT,
        POLL_INTERVAL,
        "the TypeScript synchronous split Start",
        || async {
            executor.commit_oplog(&worker.agent_id).await?;
            let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            Ok(
                if entries.iter().any(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::Start(start)
                    if start.function_name == "golem::quota::quota-token::split")
                }) {
                    Ok(())
                } else {
                    Err("split has not acquired the Store".to_string())
                },
            )
        },
    )
    .await?;
    publish.send(()).unwrap();
    let result = within(
        GATE_TIMEOUT,
        "reserve publication and same-token split",
        executor.invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key,
            "overlapQuotaSplit",
            args,
        ),
    )
    .await??;
    let Some(SchemaValue::Record { fields }) = result.value() else {
        anyhow::bail!("expected parent and child quota tokens: {result:?}");
    };
    let expected_use = fields
        .iter()
        .map(|token| match token {
            SchemaValue::QuotaToken(token) => Ok(token.expected_use),
            other => anyhow::bail!("expected quota token, got {other:?}"),
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    assert_eq!(expected_use, vec![2, 1]);
    let ReserveResult::Ok(refunded) = within(
        GATE_TIMEOUT,
        "the original two units to be refunded",
        quota.try_reserve(&mut probe, 2),
    )
    .await?
    else {
        anyhow::bail!("commit did not refund both reserved units");
    };
    quota.commit(&mut probe, refunded, 2).await;
    executor
        .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    executor.simulated_crash(&worker).await?;
    let _: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "createRelease", data_value!())
        .await?;
    assert!(
        demand.try_recv().is_err(),
        "reconstruction must not allocate quota"
    );
    executor
        .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    OplogShape::of(&history).assert_settled();
    for function in [
        "golem::quota::quota-token::reserve",
        "golem::quota::quota-token::split",
        "golem::quota::reservation::commit",
    ] {
        let starts: Vec<_> = history.iter().filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(start) if start.function_name == function)
        }).collect();
        assert_eq!(starts.len(), 1, "one original Start for {function}");
        assert_eq!(history.call(starts[0].oplog_index).ends.len(), 1);
    }
    within(GATE_TIMEOUT, "replay to preserve the consumed capacity", async {
        tokio::select! {
            result = quota.try_reserve(&mut probe, 1) => anyhow::bail!("replay repeated a refund: {result:?}"),
            pending = demand.recv() => {
                assert_eq!(pending.expect("probe demand").pending_reservations[0].amount, 1);
                Ok(())
            }
        }
    }).await??;
    Ok(())
}

#[test]
#[timeout("120s")]
async fn a_waiting_quota_reserve_yields_to_a_typescript_sibling_task(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_ts")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_quota_task_overlap(last_unique_id, deps, guest, false).await
}

#[test]
#[timeout("120s")]
async fn a_waiting_quota_reserve_yields_to_a_go_sibling_goroutine(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_go")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_quota_task_overlap(last_unique_id, deps, guest, true).await
}

/// The guest call of a quota overlap test and the promise that releases its sibling task.
struct QuotaOverlapCall {
    release: PromiseId,
    args: TypedSchemaValue,
    method: &'static str,
}

async fn check_quota_task_overlap(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    guest: &PrecompiledComponent,
    go_guest: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let resource = ResourceName("task-overlap-quota".to_string());
    let (quota, mut demand_rx, resource_definition_id) = one_unit_quota();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            quota_service: Some(quota.clone()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, guest)
        .store()
        .await?;
    let agent = agent_key!(
        if go_guest {
            "PromiseAgent"
        } else {
            "TsOverlap"
        },
        context.redis_prefix()
    );
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let create = if go_guest { "create" } else { "createRelease" };
    let QuotaOverlapCall {
        release,
        args,
        method,
    } = if go_guest {
        let index: i64 = executor
            .invoke_and_await_typed(&component, &agent, create, data_value!())
            .await?;
        QuotaOverlapCall {
            release: executor
                .promise_id(&worker, OplogIndex::from_u64(index as u64))
                .await?,
            args: data_value!(index, resource.0.clone()),
            method: "quota-overlap",
        }
    } else {
        let release: PromiseId = executor
            .invoke_and_await_typed(&component, &agent, create, data_value!())
            .await?;
        QuotaOverlapCall {
            args: data_value!(resource.0.clone(), release.clone()),
            release,
            method: "overlapQuota",
        }
    };
    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(&component, &agent, &key, method, args.clone())
        .await?;
    let demand = within(
        GATE_TIMEOUT,
        "the sibling task's quota demand",
        demand_rx.recv(),
    )
    .await?
    .expect("renewal request");
    assert_eq!(demand.resource_definition_id, resource_definition_id);
    assert_eq!(demand.epoch, 1);
    assert_eq!(demand.unused, 0);
    assert_eq!(demand.pending_reservations.len(), 1);
    assert_eq!(demand.pending_reservations[0].amount, 1);
    // Taking the slot after the failed renewal establishes that the waiter is parked.
    let mut probe = quota
        .acquire(component.environment_id, resource, 0, 0, None)
        .await;
    let ReserveResult::Ok(zero) = within(
        GATE_TIMEOUT,
        "the allocator to finish demand renewal",
        quota.try_reserve(&mut probe, 0),
    )
    .await?
    else {
        anyhow::bail!("zero-unit reservation refused");
    };
    quota.commit(&mut probe, zero, 0).await;
    executor
        .complete_promise(
            &component.environment_id,
            &release,
            b"\"approved\"".to_vec(),
        )
        .await?;
    let result = within(
        GATE_TIMEOUT,
        "the refunding sibling and waiting reserve to finish",
        executor.invoke_and_await_typed_with_key::<bool>(&component, &agent, &key, method, args),
    )
    .await??;
    assert!(result);
    executor.simulated_crash(&worker).await?;
    executor
        .invoke_and_await_agent(&component, &agent, create, data_value!())
        .await?;
    assert!(demand_rx.try_recv().is_err(), "replay must not renew quota");
    Ok(())
}

async fn check_quota_overlap(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_sdk_rust: &PrecompiledComponent,
    share_token: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let resource = ResourceName("overlap-quota".to_string());
    let epoch = LeaseEpoch(1);
    let (quota, mut demand_rx, resource_definition_id) = one_unit_quota();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            quota_service: Some(quota.clone()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let release: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;
    let mut output = executor.make_worker_log_event_stream(&worker).await?;
    let holder = IdempotencyKey::fresh();
    let waiter = IdempotencyKey::fresh();
    let waiter_resource = (!share_token).then(|| resource.0.clone());
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &holder,
            "hold_quota",
            data_value!(resource.0.clone(), release.clone(), share_token),
        )
        .await?;
    output
        .wait_for_stdout("quota holder reserved its unit\n", GATE_TIMEOUT)
        .await?;
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &waiter,
            "take_quota",
            data_value!(waiter_resource.clone()),
        )
        .await?;
    let demand = within(
        GATE_TIMEOUT,
        "the waiter to request quota renewal",
        demand_rx.recv(),
    )
    .await?
    .expect("renewal request");
    assert_eq!(demand.resource_definition_id, resource_definition_id);
    assert_eq!(demand.epoch, epoch.0);
    assert_eq!(demand.unused, 0);
    assert_eq!(demand.pending_reservations.len(), 1);
    assert_eq!(demand.pending_reservations[0].amount, 1);

    // A zero-unit reservation takes the slot after demand renewal without supplying capacity.
    let mut probe = quota
        .acquire(component.environment_id, resource.clone(), 0, 0, None)
        .await;
    let ReserveResult::Ok(zero) = within(
        GATE_TIMEOUT,
        "the allocator to finish demand renewal",
        quota.try_reserve(&mut probe, 0),
    )
    .await?
    else {
        anyhow::bail!("the zero-unit reservation was not granted");
    };
    quota.commit(&mut probe, zero, 0).await;
    let releaser = IdempotencyKey::fresh();
    within(
        GATE_TIMEOUT,
        "the worker to accept the sibling release invocation",
        executor.invoke_agent_with_key(
            &component,
            &agent,
            &releaser,
            "release_quota_holder",
            data_value!(release.clone()),
        ),
    )
    .await??;
    let released: bool = within(
        GATE_TIMEOUT,
        "a sibling invocation to release the quota holder while reserve waits",
        executor.invoke_and_await_typed_with_key(
            &component,
            &agent,
            &releaser,
            "release_quota_holder",
            data_value!(release.clone()),
        ),
    )
    .await??;
    assert!(released, "the sibling must complete the holder's promise");
    within(
        GATE_TIMEOUT,
        "the holder to return its unused unit",
        executor.invoke_and_await_agent_with_key(
            &component,
            &agent,
            &holder,
            "hold_quota",
            data_value!(resource.0.clone(), release, share_token),
        ),
    )
    .await??;
    within(
        GATE_TIMEOUT,
        "the waiter to consume the returned unit",
        executor.invoke_and_await_agent_with_key(
            &component,
            &agent,
            &waiter,
            "take_quota",
            data_value!(waiter_resource),
        ),
    )
    .await??;
    assert!(
        demand_rx.try_recv().is_err(),
        "no renewal supplied the waiter's grant"
    );
    Ok(())
}

/// The agent type reports `serial = false`. An invocation and the background work spawned by an
/// earlier invocation update the same agent value, and a real restart replays that value with
/// the additions in the order they ran.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_non_serial_agent_shares_its_value_with_its_background_work(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let serial_of = |type_name: &str| {
        component
            .metadata
            .agent_types
            .iter()
            .find(|agent| agent.declaration.type_name.0 == type_name)
            .map(|agent| agent.declaration.serial)
    };
    assert_eq!(serial_of("SharedTally"), Some(false));
    assert_eq!(serial_of("Tally"), Some(true));

    let agent = agent_key!("SharedTally", context.redis_prefix());
    executor.start_agent(&component.id, agent.clone()).await?;
    let release: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;

    let total: u64 = executor
        .invoke_and_await_typed(
            &component,
            &agent,
            "add_when_released",
            data_value!(Option::<PromiseId>::None, 3u64),
        )
        .await?;
    assert_eq!(total, 3);
    let returned: String = executor
        .invoke_and_await_typed(
            &component,
            &agent,
            "add_in_background",
            data_value!(release.clone(), 4u64),
        )
        .await?;
    assert_eq!(returned, "returned");

    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    let total: u64 = executor
        .invoke_and_await_typed(
            &component,
            &agent,
            "add_when_released",
            data_value!(Option::<PromiseId>::None, 5u64),
        )
        .await?;
    assert_eq!(total, 12);

    let executor = executor.restart(Teardown::Drop).await?;
    let total: u64 = executor
        .invoke_and_await_typed(&component, &agent, "total", data_value!())
        .await?;
    let additions: Vec<u64> = executor
        .invoke_and_await_typed(&component, &agent, "additions", data_value!())
        .await?;
    assert_eq!(total, 12);
    assert_eq!(additions, vec![3, 4, 5]);

    drop(executor);
    Ok(())
}

/// Where each `observe_when_released` invocation's `AgentInvocationStarted` and
/// `AgentInvocationFinished` lie in the agent's oplog, with its invocation id as the guest
/// reports it (`<agent uuid>.<id>`), in the order the invocations started.
async fn observed_invocations(
    executor: &impl TestDsl,
    agent_id: &OwnedAgentId,
) -> anyhow::Result<Vec<(String, OplogIndex, Option<OplogIndex>)>> {
    method_invocations(executor, agent_id, "observe_when_released").await
}

/// Where each invocation of `method` has its `AgentInvocationStarted` and its
/// `AgentInvocationFinished` in the agent's oplog, with its invocation id as the guest reports it
/// (`<agent uuid>.<id>`), in the order the invocations started.
async fn method_invocations(
    executor: &impl TestDsl,
    agent_id: &OwnedAgentId,
    method: &str,
) -> anyhow::Result<Vec<(String, OplogIndex, Option<OplogIndex>)>> {
    let oplog = executor.get_oplog(agent_id, OplogIndex::INITIAL).await?;
    let mut invocations: Vec<(golem_common::model::InvocationId, OplogIndex)> = Vec::new();
    for entry in &oplog {
        if let PublicOplogEntry::AgentInvocationStarted(params) = &entry.entry
            && let PublicAgentInvocation::AgentMethodInvocation(call) = &params.invocation
            && call.method_name == method
        {
            invocations.push((call.invocation_id, entry.oplog_index));
        }
    }
    Ok(invocations
        .into_iter()
        .map(|(invocation_id, started)| {
            let finished = oplog
                .iter()
                .find(|entry| {
                    matches!(
                        &entry.entry,
                        PublicOplogEntry::AgentInvocationFinished(params)
                            if params.invocation_id == invocation_id
                    )
                })
                .map(|entry| entry.oplog_index);
            (
                format!("{}.{invocation_id}", agent_id.agent_id),
                started,
                finished,
            )
        })
        .collect())
}

/// The oplog index of the constructor's `AgentInvocationFinished`, if it is there.
fn constructor_finished(
    oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex],
) -> Option<OplogIndex> {
    let constructor = oplog.iter().find_map(|entry| match &entry.entry {
        PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
            PublicAgentInvocation::AgentInitialization(call) => Some(call.invocation_id),
            _ => None,
        },
        _ => None,
    })?;
    oplog
        .iter()
        .find(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationFinished(params)
                    if params.invocation_id == constructor
            )
        })
        .map(|entry| entry.oplog_index)
}

/// O2: on an agent that is not serial, a call that arrives while the constructor runs waits
/// until the constructor has its result, and only then starts. The constructor creates a promise
/// and waits for it; the call is accepted meanwhile but does not start. After the promise completes, the
/// call sees the constructed value and its `AgentInvocationStarted` lies after the constructor's
/// `AgentInvocationFinished`. A real restart replays the same order.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_call_during_the_constructor_starts_after_its_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("GatedSharedTally", context.redis_prefix());
    let agent_id = crate::agent::keyed_agent_id(component.environment_id, &agent);

    let construction = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        async move { executor.start_agent(&component.id, agent).await }
    });
    let promise_start = poll_until(
        Duration::from_secs(30),
        Duration::from_millis(10),
        "the promise of the constructor",
        || async {
            let promise_start = executor
                .get_oplog(&agent_id, OplogIndex::INITIAL)
                .await
                .ok()
                .and_then(|oplog| {
                    oplog.into_iter().find_map(|entry| match &entry.entry {
                        PublicOplogEntry::Start(start)
                            if start.function_name.ends_with("create_promise") =>
                        {
                            Some(entry.oplog_index)
                        }
                        _ => None,
                    })
                });
            Ok(promise_start.ok_or_else(|| "no create_promise call".to_string()))
        },
    )
    .await?;
    let release = PromiseId {
        agent_id: agent_id.agent_id,
        fingerprint: executor.get_worker_metadata(&agent_id).await?.fingerprint,
        oplog_idx: promise_start,
    };
    let call = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        async move {
            executor
                .invoke_and_await_typed::<bool>(&component, &agent, "constructed", data_value!())
                .await
        }
    });
    poll_until(
        Duration::from_secs(30),
        Duration::from_millis(10),
        "the acceptance of the call",
        || async {
            let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
            if !oplog.iter().any(|entry| {
                matches!(&entry.entry, PublicOplogEntry::PendingAgentInvocation(params)
                    if matches!(&params.invocation, PublicAgentInvocation::AgentMethodInvocation(call)
                        if call.method_name == "constructed"))
            }) {
                return Ok(Err("the call is not pending".to_string()));
            }
            assert!(
                method_invocations(&executor, &agent_id, "constructed")
                    .await?
                    .is_empty(),
                "the call started while the constructor ran"
            );
            Ok(Ok(()))
        },
    )
    .await?;
    assert!(!construction.is_finished(), "the constructor did not wait");

    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    construction.await??;
    assert!(call.await??, "the call ran before the constructor's result");
    let check_order = async |executor: &TestWorkerExecutor| -> anyhow::Result<()> {
        let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
        let finished = constructor_finished(&oplog).expect("the constructor has its result");
        let calls = method_invocations(executor, &agent_id, "constructed").await?;
        assert!(!calls.is_empty(), "the call has no start");
        assert!(
            calls[0].1 > finished,
            "the call started at {} before the constructor's result at {finished}",
            calls[0].1
        );
        Ok(())
    };
    check_order(&executor).await?;

    let executor = executor.restart(Teardown::Drop).await?;
    assert!(
        executor
            .invoke_and_await_typed::<bool>(&component, &agent, "constructed", data_value!())
            .await?
    );
    check_order(&executor).await?;

    drop(executor);
    Ok(())
}

/// O2: on an agent that is not serial, a call that arrives while a manual update loads its
/// snapshot starts only after the load. The `SharedUpdateTest` of the update's target revision
/// waits on a timer in its snapshot load. The call is accepted after the update saved the
/// snapshot of the old revision (its `PendingUpdate`) and before the update succeeded; it sees the loaded value, and
/// its `AgentInvocationStarted` lies after the `SuccessfulUpdate`. A real restart keeps the
/// order.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_call_during_a_manual_update_snapshot_load_starts_after_the_load(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v2)
        .store()
        .await?;
    let agent = agent_key!("SharedUpdateTest");
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let total: u64 = executor
        .invoke_and_await_typed(&component, &agent, "add", data_value!(5u64))
        .await?;
    assert_eq!(total, 5);
    let updated = executor
        .update_component(&component.id, "it_agent_update_v3_release")
        .await?;

    executor
        .manual_update_worker(&agent_id, updated.revision, false)
        .await?;
    poll_until(
        Duration::from_secs(30),
        Duration::from_millis(10),
        "the snapshot of the manual update",
        || async {
            let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
            let update_started = oplog
                .iter()
                .any(|entry| matches!(entry.entry, PublicOplogEntry::PendingUpdate(_)));
            Ok(if update_started {
                Ok(())
            } else {
                Err("no pending update".to_string())
            })
        },
    )
    .await?;
    let call = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        async move {
            executor
                .invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!())
                .await
        }
    });
    poll_until(
        Duration::from_secs(30),
        Duration::from_millis(10),
        "the acceptance of the call",
        || async {
            let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
            let accepted = oplog.iter().any(|entry| {
                matches!(&entry.entry, PublicOplogEntry::PendingAgentInvocation(params)
                    if matches!(&params.invocation, PublicAgentInvocation::AgentMethodInvocation(call)
                        if call.method_name == "total"))
            });
            if !accepted {
                return Ok(Err("the call is not pending".to_string()));
            }
            assert!(
                !oplog
                    .iter()
                    .any(|entry| matches!(entry.entry, PublicOplogEntry::SuccessfulUpdate(_))),
                "the update ended before the call arrived, so the test shows nothing"
            );
            Ok(Ok(()))
        },
    )
    .await?;

    assert_eq!(call.await??, 5, "the call ran before the snapshot load");
    let check_order = async |executor: &TestWorkerExecutor| -> anyhow::Result<()> {
        let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
        let updated_at = oplog
            .iter()
            .find(|entry| matches!(entry.entry, PublicOplogEntry::SuccessfulUpdate(_)))
            .map(|entry| entry.oplog_index)
            .expect("the update succeeded");
        let calls = method_invocations(executor, &agent_id, "total").await?;
        assert!(!calls.is_empty(), "the call has no start");
        assert!(
            calls[0].1 > updated_at,
            "the call started at {} before the update succeeded at {updated_at}",
            calls[0].1
        );
        Ok(())
    };
    check_order(&executor).await?;
    assert!(
        executor
            .invoke_and_await_typed::<bool>(&component, &agent, "loaded", data_value!())
            .await?
    );

    let executor = executor.restart(Teardown::Drop).await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!())
            .await?,
        5
    );
    check_order(&executor).await?;

    drop(executor);
    Ok(())
}

/// S3 acceptance: two invocations of a `serial = false` agent run in one Store at once. A waits
/// on a promise; B starts, runs and returns while A waits. Each one reads its own invocation id
/// and its own caller after its wait, and both update the one agent value. A real restart
/// replays both, in the order they ran.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_second_invocation_runs_and_returns_while_the_first_waits(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let release: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;

    let account_a = AccountId::new();
    let account_b = AccountId::new();
    let first = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        let release = release.clone();
        async move {
            executor
                .invoke_and_await_agent_as_caller(
                    &component,
                    &agent,
                    callers::account(account_a),
                    "observe_when_released",
                    data_value!(Some(release), 1u64),
                )
                .await?
                .into_typed::<String>()
        }
    });
    poll_until(
        Duration::from_secs(30),
        Duration::from_millis(50),
        "the start of the first invocation",
        || async {
            Ok(
                if observed_invocations(&executor, &agent_id).await?.is_empty() {
                    Err("no observed invocation".to_string())
                } else {
                    Ok(())
                },
            )
        },
    )
    .await?;

    // B must not wait for A: A's promise is completed only after B returned.
    let second = within(
        SETTLE_TIMEOUT,
        "the second invocation, which must not wait for the first",
        executor.invoke_and_await_agent_as_caller(
            &component,
            &agent,
            callers::account(account_b),
            "observe_when_released",
            data_value!(Option::<PromiseId>::None, 2u64),
        ),
    )
    .await??
    .into_typed::<String>()?;
    assert!(!first.is_finished(), "the first invocation did not wait");

    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    let first = first.await??;

    let invocations = observed_invocations(&executor, &agent_id).await?;
    assert_eq!(invocations.len(), 2);
    let (a_id, a_started, a_finished) = invocations[0].clone();
    let (b_id, b_started, b_finished) = invocations[1].clone();
    let (a_finished, b_finished) = (
        a_finished.expect("the first invocation finished"),
        b_finished.expect("the second invocation finished"),
    );
    assert!(
        a_started < b_started && b_started < b_finished && b_finished < a_finished,
        "B starts and finishes inside A: A {a_started}..{a_finished}, B {b_started}..{b_finished}"
    );
    let (a_observed_id, a_caller) = first.split_once(' ').expect("id and caller");
    let (b_observed_id, b_caller) = second.split_once(' ').expect("id and caller");
    assert_eq!(a_observed_id, a_id);
    assert_eq!(b_observed_id, b_id);
    assert!(
        a_caller.contains(&account_a.to_string()) && !a_caller.contains(&account_b.to_string()),
        "A reads its own caller: {a_caller}"
    );
    assert!(
        b_caller.contains(&account_b.to_string()) && !b_caller.contains(&account_a.to_string()),
        "B reads its own caller: {b_caller}"
    );

    let executor = executor.restart(Teardown::Drop).await?;
    let total: u64 = executor
        .invoke_and_await_typed(&component, &agent, "total", data_value!())
        .await?;
    let additions: Vec<u64> = executor
        .invoke_and_await_typed(&component, &agent, "additions", data_value!())
        .await?;
    assert_eq!(total, 3);
    assert_eq!(additions, vec![2, 1]);

    drop(executor);
    Ok(())
}

/// The code of one invocation can use a span handle that another invocation started. A starts a
/// span, keeps it in the agent value and waits; B sets an attribute on the span and finishes it.
/// B does not trap, the attribute and the finish are recorded for A's span, and a real restart
/// replays both invocations.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn another_invocation_sets_attributes_of_a_held_span(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let release: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;

    let holder = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        let release = release.clone();
        async move {
            executor
                .invoke_and_await_typed::<String>(
                    &component,
                    &agent,
                    "hold_span_until_released",
                    data_value!(release),
                )
                .await
        }
    });
    poll_until(
        Duration::from_secs(30),
        Duration::from_millis(50),
        "the start of the invocation that holds the span",
        || async {
            Ok(
                if method_invocations(&executor, &agent_id, "hold_span_until_released")
                    .await?
                    .is_empty()
                {
                    Err("the holder did not start".to_string())
                } else {
                    Ok(())
                },
            )
        },
    )
    .await?;

    let finished: bool = within(
        SETTLE_TIMEOUT,
        "the invocation that finishes the held span",
        executor.invoke_and_await_typed(
            &component,
            &agent,
            "finish_held_span",
            data_value!("from-b".to_string()),
        ),
    )
    .await??;
    assert!(finished, "B finds the span that A holds");

    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    let span_id = holder.await??;

    let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
    let attributes: Vec<(String, String)> = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::End(EndParams {
                span_attributes: Some(span_attributes),
                ..
            }) if span_attributes.span_id.to_string() == span_id => {
                Some(span_attributes.attributes.iter().map(|attribute| {
                    let PublicAttributeValue::String(value) = &attribute.value;
                    (attribute.key.clone(), value.value.clone())
                }))
            }
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(
        attributes,
        vec![("value".to_string(), "from-b".to_string())],
        "B's attribute is recorded for A's span"
    );
    assert!(
        oplog.iter().any(|entry| matches!(
            &entry.entry,
            PublicOplogEntry::End(EndParams { span_finished: Some(span_finished), .. })
                if span_finished.span_id.to_string() == span_id
        )),
        "B's finish is recorded for A's span"
    );

    let executor = executor.restart(Teardown::Drop).await?;
    let total: u64 = executor
        .invoke_and_await_typed(&component, &agent, "total", data_value!())
        .await?;
    assert_eq!(
        total, 0,
        "the agent replays both invocations after the restart"
    );

    drop(executor);
    Ok(())
}

/// A new invocation starts only where the guest blocks, live and in replay: the start is one
/// async event per block. A yields to the host in a loop, counting each yield, and only then
/// waits on a promise. B, called while A yields, adds the count it sees. B starts once A blocks
/// on the promise, so it sees every yield, and a real restart replays the same addition. A start
/// at the arrival of B's call would see a part of the count live, and another part in replay.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_new_invocation_starts_where_the_guest_blocks(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const SPINS: u64 = 200_000;
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let release: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;

    let first = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        let release = release.clone();
        async move {
            executor
                .invoke_and_await_typed::<u64>(
                    &component,
                    &agent,
                    "spin_then_wait",
                    data_value!(SPINS, release),
                )
                .await
        }
    });
    poll_until(
        Duration::from_secs(30),
        Duration::from_millis(10),
        "the start of spin_then_wait",
        || async {
            Ok(
                if method_invocations(&executor, &agent_id, "spin_then_wait")
                    .await?
                    .is_empty()
                {
                    Err("spin_then_wait has not started".to_string())
                } else {
                    Ok(())
                },
            )
        },
    )
    .await?;

    let seen: u64 = executor
        .invoke_and_await_typed(&component, &agent, "add_spins", data_value!())
        .await?;
    assert_eq!(seen, SPINS, "B started before A blocked");
    assert!(!first.is_finished(), "the first invocation did not wait");
    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    assert_eq!(first.await??, SPINS);

    let executor = executor.restart(Teardown::Drop).await?;
    let additions: Vec<u64> = executor
        .invoke_and_await_typed(&component, &agent, "additions", data_value!())
        .await?;
    assert_eq!(additions, vec![SPINS]);

    drop(executor);
    Ok(())
}

/// A serial agent becomes idle even with a spawned task parked on an in-guest channel.
/// Its next method must be admitted so it can wake that task.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_parked_rust_task_allows_a_serial_agent_to_become_idle(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("BackgroundWork", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;

    let result: String = executor
        .invoke_and_await_typed(&component, &agent, "leave_waiter", data_value!())
        .await?;
    assert_eq!(result, "returned");
    executor
        .wait_for_status(&agent_id, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
    assert!(started_and_settled(&oplog, "leave_waiter").1.is_some());
    OplogShape::of(&oplog).assert_settled();

    let woken: u64 = executor
        .invoke_and_await_typed(&component, &agent, "wake_waiters", data_value!())
        .await?;
    assert_eq!(woken, 1, "the next serial method wakes the parked task");
    let completions: u64 = executor
        .invoke_and_await_typed(&component, &agent, "completions", data_value!())
        .await?;
    assert_eq!(
        completions, 1,
        "the serial gate runs the woken task to its end before the next method starts"
    );

    drop(executor);
    Ok(())
}

/// Work that resumes after its invocation settled is agent-level work, and it keeps running
/// after the last invocation of the busy period settled (D8: the agent is busy while it runs). A
/// leaves background work that waits on in-guest state, so A settles at idle; B wakes it and
/// returns. The woken work then waits on a timer with no call in flight, and its timer
/// completes, and its commit makes its entries visible, without any further invocation. The
/// woken work still belongs to A, so its timer is numbered under A's anchor. A real restart
/// replays the woken work once.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn agent_level_work_runs_after_the_last_invocation_settled(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let left: String = executor
        .invoke_and_await_typed(
            &component,
            &agent,
            "leave_waiter",
            data_value!(300u64, 5u64),
        )
        .await?;
    assert_eq!(left, "returned");
    let woken: u64 = executor
        .invoke_and_await_typed(&component, &agent, "wake_waiters", data_value!())
        .await?;
    assert_eq!(woken, 1);

    let (oplog, woken_timer) = woken_entry(&executor, &agent_id, "leave_waiter", |entry| {
        matches!(entry, PublicOplogEntry::Start(params) if params.function_name.ends_with("wait-for"))
    })
    .await?;
    let (left, _) = started_and_settled(&oplog, "leave_waiter");
    let timer = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params) if entry.oplog_index == woken_timer => Some(params),
            _ => None,
        })
        .expect("the woken timer is a Start");
    assert_eq!(
        timer.invocation_id.map(|id| (id.anchor, id.ordinal)),
        Some((left, 1)),
        "the woken work belongs to the invocation that started it (Rule 8) and continues its \
         numbering after the timer that leave_waiter waited on before it returned"
    );
    let total: u64 = executor
        .invoke_and_await_typed(&component, &agent, "total", data_value!())
        .await?;
    assert_eq!(total, 5);

    let executor = executor.restart(Teardown::Drop).await?;
    let total: u64 = executor
        .invoke_and_await_typed(&component, &agent, "total", data_value!())
        .await?;
    assert_eq!(total, 5, "the restarted agent replays the woken work once");

    drop(executor);
    Ok(())
}

/// The `AgentInvocationStarted` of the first invocation of `method`, and its invocation ID.
fn started(oplog: &[PublicOplogEntryWithIndex], method: &str) -> (OplogIndex, InvocationId) {
    oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
                PublicAgentInvocation::AgentMethodInvocation(call)
                    if call.method_name == method =>
                {
                    Some((entry.oplog_index, call.invocation_id))
                }
                _ => None,
            },
            _ => None,
        })
        .unwrap_or_else(|| panic!("{method} started"))
}

/// The `AgentInvocationStarted` and the `AgentInvocationSettled` of the first invocation of
/// `method`.
fn started_and_settled(
    oplog: &[PublicOplogEntryWithIndex],
    method: &str,
) -> (OplogIndex, Option<OplogIndex>) {
    let (started, invocation_id) = started(oplog, method);
    let settled = oplog.iter().find_map(|entry| match &entry.entry {
        PublicOplogEntry::AgentInvocationSettled(params)
            if params.invocation_id == invocation_id =>
        {
            Some(entry.oplog_index)
        }
        _ => None,
    });
    (started, settled)
}

/// The invocation that the live output names for the next stdout write of `line`.
async fn live_line_source(
    output: &mut impl WorkerLogEventStream,
    line: &str,
) -> anyhow::Result<Option<InvocationId>> {
    within(GATE_TIMEOUT, format!("the live line {line:?}"), async {
        while let Some(event) = output.message().await? {
            if let Some(log_event::Event::Stdout(stdout)) = event.event
                && stdout.message == line
            {
                return Ok(stdout.invocation_id.map(Into::into));
            }
        }
        anyhow::bail!("the output ended before the line {line:?}")
    })
    .await?
}

/// Waits until the background work that `method` left, woken after `method` settled, recorded
/// the entry that `woken` selects, and its `End` when the entry is a `Start`, with no further
/// invocation. Returns the oplog and the index of the entry.
async fn woken_entry(
    executor: &impl TestDsl,
    agent_id: &OwnedAgentId,
    method: &str,
    woken: impl Fn(&PublicOplogEntry) -> bool,
) -> anyhow::Result<(Vec<PublicOplogEntryWithIndex>, OplogIndex)> {
    poll_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        format!("the woken background work of {method} to record its entry"),
        || async {
            let oplog = executor.get_oplog(agent_id, OplogIndex::INITIAL).await?;
            let Some(settled) = started_and_settled(&oplog, method).1 else {
                return Ok(Err(format!("{method} has not settled")));
            };
            let Some(entry) = oplog
                .iter()
                .find(|entry| entry.oplog_index > settled && woken(&entry.entry))
            else {
                return Ok(Err(format!("nothing woken after {settled}")));
            };
            let ended = !matches!(entry.entry, PublicOplogEntry::Start(_))
                || oplog.iter().any(|end| {
                    matches!(&end.entry, PublicOplogEntry::End(params)
                        if params.start_index == entry.oplog_index)
                });
            Ok(if ended {
                Ok((oplog.clone(), entry.oplog_index))
            } else {
                Err(format!("the Start at {} has not ended", entry.oplog_index))
            })
        },
    )
    .await
}

/// A leaves background work that waits on in-guest state and settles; B wakes it. The woken
/// work does `action` and records `selected`, which belongs to A (Rule 8): it is numbered under
/// A's anchor, not under B's, which the loop runs at the call. A real restart replays it, and
/// the replayed agent keeps its effect once. With an `http_peer`, the woken work sends its
/// request to it, and the peer sees one request, which the replay does not send again.
async fn woken_work_of_a_settled_invocation_replays_under_its_anchor(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    agent_sdk_rust: &PrecompiledComponent,
    action: &str,
    http_peer: Option<&FlakyHttpServer>,
    selected: impl Fn(&PublicOplogEntry) -> Option<Option<OplogIndex>>,
) -> anyhow::Result<()> {
    let url = http_peer.map(|peer| peer.url.clone()).unwrap_or_default();
    let requests = || http_peer.map(|peer| peer.connections.load(Ordering::SeqCst));
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let left: String = executor
        .invoke_and_await_typed(&component, &agent, "leave_worker", data_value!(action, url))
        .await?;
    assert_eq!(left, "returned");
    let woken: u64 = executor
        .invoke_and_await_typed(&component, &agent, "wake_waiters", data_value!())
        .await?;
    assert_eq!(woken, 1);

    let (oplog, entry) = woken_entry(&executor, &agent_id, "leave_worker", |entry| {
        selected(entry).is_some()
    })
    .await?;
    let (left, _) = started_and_settled(&oplog, "leave_worker");
    let recorded = oplog
        .iter()
        .find(|candidate| candidate.oplog_index == entry)
        .and_then(|candidate| selected(&candidate.entry))
        .expect("the woken entry is selected");
    assert_eq!(
        recorded,
        Some(left),
        "the woken {action} belongs to leave_worker, not to wake_waiters"
    );
    // The woken work adds to the total after it recorded the entry.
    poll_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        format!("the woken {action} to add to the total"),
        || async {
            let total: u64 = executor
                .invoke_and_await_typed(&component, &agent, "total", data_value!())
                .await?;
            Ok(match total {
                1 => Ok(()),
                total => Err(format!("the total is {total}")),
            })
        },
    )
    .await?;
    assert_eq!(
        requests(),
        http_peer.map(|_| 1),
        "the woken {action} sends one request"
    );

    let executor = executor.restart(Teardown::Drop).await?;
    let total: u64 = executor
        .invoke_and_await_typed(&component, &agent, "total", data_value!())
        .await?;
    assert_eq!(
        total, 1,
        "the restarted agent replays the woken {action} once"
    );
    assert_eq!(
        requests(),
        http_peer.map(|_| 1),
        "the replay of the woken {action} sends no request again"
    );

    drop(executor);
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_retry_policy_change_of_woken_work_replays_under_its_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    woken_work_of_a_settled_invocation_replays_under_its_anchor(
        deps,
        last_unique_id,
        agent_sdk_rust,
        "set-policy",
        None,
        |entry| match entry {
            PublicOplogEntry::SetRetryPolicy(params) => {
                Some(params.invocation_id.map(|id| id.anchor))
            }
            _ => None,
        },
    )
    .await
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_custom_durable_invocation_of_woken_work_replays_under_its_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    woken_work_of_a_settled_invocation_replays_under_its_anchor(
        deps,
        last_unique_id,
        agent_sdk_rust,
        "custom",
        None,
        |entry| match entry {
            PublicOplogEntry::Start(params) if params.function_name.ends_with("woken") => {
                Some(params.invocation_id.map(|id| id.anchor))
            }
            _ => None,
        },
    )
    .await
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_request_body_write_of_woken_work_replays_under_its_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let server = crate::background_work::start_flaky_http_server(0).await;
    woken_work_of_a_settled_invocation_replays_under_its_anchor(
        deps,
        last_unique_id,
        agent_sdk_rust,
        "http",
        Some(&server),
        |entry| match entry {
            PublicOplogEntry::Start(params) if params.function_name.ends_with("contents-write") => {
                Some(params.invocation_id.map(|id| id.anchor))
            }
            _ => None,
        },
    )
    .await
}

/// A leaves background work that waits on in-guest state and settles; B writes a line, wakes the
/// work and runs until the woken work wrote its line. The recorded line belongs to its writer A
/// (Rule 8), as the guest calls of that work do, and not to B, which the loop runs at the write.
/// The live stdout of that moment names the same invocations as the recorded log.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_recorded_line_of_woken_work_names_the_invocation_that_left_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let mut output = executor.make_worker_log_event_stream(&agent_id).await?;
    let left: String = executor
        .invoke_and_await_typed(&component, &agent, "leave_worker", data_value!("print", ""))
        .await?;
    assert_eq!(left, "returned");
    let woken: u64 = executor
        .invoke_and_await_typed(&component, &agent, "wake_until_woken_line", data_value!())
        .await?;
    assert_eq!(woken, 1);

    let (oplog, woken_line) = woken_entry(
        &executor,
        &agent_id,
        "leave_worker",
        |entry| matches!(entry, PublicOplogEntry::Log(log) if log.message == "woken line\n"),
    )
    .await?;
    let (_, leaving) = started(&oplog, "leave_worker");
    let (waking_started, waking) = started(&oplog, "wake_until_woken_line");
    let waking_finished = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationFinished(params) if params.invocation_id == waking => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("wake_until_woken_line finished");
    assert!(
        waking_started < woken_line && woken_line < waking_finished,
        "the woken line at {woken_line} is written while wake_until_woken_line runs, from \
         {waking_started} to {waking_finished}"
    );
    let line_source = |message: &str| {
        oplog
            .iter()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::Log(log) if log.message == message => Some(log.invocation_id),
                _ => None,
            })
            .unwrap_or_else(|| panic!("the oplog records the line {message:?}"))
    };
    assert_eq!(
        line_source("woken line\n"),
        Some(leaving),
        "a line of woken work names leave_worker, which left the work, not wake_until_woken_line, \
         which runs at the write"
    );
    assert_eq!(
        line_source("waking line\n"),
        Some(waking),
        "a line of wake_until_woken_line's own code names wake_until_woken_line"
    );

    for (line, writer) in [("waking line\n", waking), ("woken line\n", leaving)] {
        assert_eq!(live_line_source(&mut output, line).await?, Some(writer));
    }

    drop(executor);
    Ok(())
}

/// A leaves background work that waits on in-guest state and settles. With `hold_open`, B
/// starts and waits on a promise. A short C wakes the work and ends; the work then waits on a
/// timer and writes a line after C ended, while B still runs or while no invocation runs. The
/// recorded and the live line name their writer A (Rule 8) in both cases, not C, whose call ended,
/// and not the absence of an invocation.
async fn a_late_line_of_woken_work_names_the_invocation_that_left_it(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    agent_sdk_rust: &PrecompiledComponent,
    hold_open: bool,
) -> anyhow::Result<()> {
    const LATE_LINE: &str = "late woken line\n";
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let mut output = executor.make_worker_log_event_stream(&agent_id).await?;
    let release: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;
    let left: String = executor
        .invoke_and_await_typed(
            &component,
            &agent,
            "leave_worker",
            data_value!("print-later", ""),
        )
        .await?;
    assert_eq!(left, "returned");
    if hold_open {
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                &IdempotencyKey::fresh(),
                "add_when_released",
                data_value!(Some(release.clone()), 1u64),
            )
            .await?;
        wait_for_started(&executor, &agent_id, "add_when_released", 1).await?;
    }
    let woken: u64 = executor
        .invoke_and_await_typed(&component, &agent, "wake_waiters", data_value!())
        .await?;
    assert_eq!(woken, 1);

    let (oplog, late_line) = woken_entry(
        &executor,
        &agent_id,
        "leave_worker",
        |entry| matches!(entry, PublicOplogEntry::Log(log) if log.message == LATE_LINE),
    )
    .await?;
    let (_, leaving) = started(&oplog, "leave_worker");
    let (_, waking_settled) = started_and_settled(&oplog, "wake_waiters");
    let waking_settled = waking_settled.expect("wake_waiters settled");
    assert!(
        waking_settled < late_line,
        "the late line at {late_line} is written after wake_waiters settled at {waking_settled}"
    );
    assert!(
        !oplog.iter().any(|entry| entry.oplog_index > waking_settled
            && matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_))),
        "no invocation starts after wake_waiters settled"
    );
    if hold_open {
        assert_eq!(
            started_and_settled(&oplog, "add_when_released").1,
            None,
            "add_when_released still runs when the late line is written"
        );
    }
    let line_source = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Log(log) if log.message == LATE_LINE => Some(log.invocation_id),
            _ => None,
        })
        .expect("the oplog records the late line");
    assert_eq!(
        line_source,
        Some(leaving),
        "a late line of woken work names leave_worker, which left the work (hold_open: {hold_open})"
    );

    if hold_open {
        executor
            .complete_promise(&component.environment_id, &release, vec![1])
            .await?;
    }
    assert_eq!(
        live_line_source(&mut output, LATE_LINE).await?,
        Some(leaving),
        "the live line names the invocation that the recorded line names"
    );
    drop(executor);
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_late_line_of_woken_work_names_its_invocation_while_another_runs(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    a_late_line_of_woken_work_names_the_invocation_that_left_it(
        deps,
        last_unique_id,
        agent_sdk_rust,
        true,
    )
    .await
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_late_line_of_woken_work_names_its_invocation_at_idle(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    a_late_line_of_woken_work_names_the_invocation_that_left_it(
        deps,
        last_unique_id,
        agent_sdk_rust,
        false,
    )
    .await
}

/// Filesystem effects take one recorded order. A creates directories while B probes which of them
/// exist, both with async Preview 3 calls. Each effect appends a `FilesystemOrderingPoint` after
/// the `End` of its permission check and before its `CompletionDelivered`, and the effects run in
/// the order of their points, so each probe finds a directory exactly when its creation has an
/// earlier point. A real restart replays the effects in that order: the replayed agent keeps the
/// counts that B returned, and the replay records no ordering point again.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn overlapping_filesystem_effects_replay_in_their_recorded_order(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const ROUNDS: u64 = 8;
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let release: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;

    let spawn_invocation = |method: &'static str, params: TypedSchemaValue| {
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(&component, &agent, method, params)
                .await
        })
    };
    let writer = spawn_invocation(
        "make_directories",
        data_value!(release.clone(), "w".to_string(), ROUNDS),
    );
    let lister = spawn_invocation(
        "count_directories",
        data_value!(release.clone(), "w".to_string(), ROUNDS),
    );
    wait_for_started(&executor, &agent_id, "make_directories", 1).await?;
    wait_for_started(&executor, &agent_id, "count_directories", 1).await?;
    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    let created: u64 = writer.await??.into_typed()?;
    let counts: Vec<u64> = lister.await??.into_typed()?;
    assert_eq!(created, ROUNDS);

    let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
    let invocation_of = |method: &str| {
        oplog
            .iter()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
                    PublicAgentInvocation::AgentMethodInvocation(call)
                        if call.method_name == method =>
                    {
                        Some(entry.oplog_index)
                    }
                    _ => None,
                },
                _ => None,
            })
            .expect("the invocation started")
    };
    let (writer_id, lister_id) = (
        invocation_of("make_directories"),
        invocation_of("count_directories"),
    );
    let position = |predicate: &dyn Fn(&PublicOplogEntry) -> bool| {
        oplog
            .iter()
            .find(|entry| predicate(&entry.entry))
            .map(|entry| entry.oplog_index)
    };
    let mut created_before = 0u64;
    let mut probes = 0u64;
    let mut expected_counts = vec![0u64; ROUNDS as usize];
    let mut points = 0;
    for entry in &oplog {
        let PublicOplogEntry::FilesystemOrderingPoint(point) = &entry.entry else {
            continue;
        };
        points += 1;
        assert_eq!(point.point, 0);
        let invocation = oplog
            .iter()
            .find_map(|start| match &start.entry {
                PublicOplogEntry::Start(params) if start.oplog_index == point.anchor => {
                    Some(params.invocation_id.map(|invocation| invocation.anchor))
                }
                _ => None,
            })
            .expect("the anchor of an ordering point is a Start");
        let end = position(&|candidate| {
            matches!(candidate, PublicOplogEntry::End(params) if params.start_index == point.anchor)
        })
        .expect("the anchor has an End");
        let delivered = position(&|candidate| {
            matches!(
                candidate,
                PublicOplogEntry::CompletionDelivered(params) if params.start_index == point.anchor
            )
        })
        .expect("the anchor's completion was delivered");
        assert!(
            end < entry.oplog_index && entry.oplog_index < delivered,
            "the ordering point at {} lies between the End at {end} and the delivery at {delivered}",
            entry.oplog_index
        );
        if invocation == Some(writer_id) {
            created_before += 1;
        } else {
            assert_eq!(invocation, Some(lister_id));
            // The lister probes `w0` .. `w7` in order in each round, and the writer creates them
            // in that order, so the probe of `w<i>` finds it when more than `i` creations have
            // an earlier ordering point.
            let (round, name) = (probes / ROUNDS, probes % ROUNDS);
            if created_before > name {
                expected_counts[round as usize] += 1;
            }
            probes += 1;
        }
    }
    assert_eq!(created_before, ROUNDS);
    assert_eq!(probes, ROUNDS * ROUNDS);
    assert_eq!(
        counts, expected_counts,
        "each probe finds the directories whose creation has an earlier ordering point"
    );

    let executor = executor.restart(Teardown::Drop).await?;
    let replayed: Vec<u64> = executor
        .invoke_and_await_typed(&component, &agent, "directory_counts", data_value!())
        .await?;
    assert_eq!(
        replayed, counts,
        "replay applies the effects in the recorded order"
    );
    let replayed_points = executor
        .get_oplog(&agent_id, OplogIndex::INITIAL)
        .await?
        .iter()
        .filter(|entry| matches!(entry.entry, PublicOplogEntry::FilesystemOrderingPoint(_)))
        .count();
    assert_eq!(
        replayed_points, points,
        "replay records no ordering point again"
    );

    drop(executor);
    Ok(())
}

/// A synchronous host call holds the whole instance until it returns, so no event of another
/// invocation is released while it runs. A creates directories with async Preview 3 calls while B
/// lists them with the synchronous `read-directory`; each of A's completions then reaches A where
/// it was released, and the recorded order of the deliveries is enough for replay. A real
/// restart replays both invocations to the end with B's counts, which each count the creations
/// whose ordering points lie before the listing's.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_synchronous_listing_beside_async_effects_replays_after_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const ROUNDS: u64 = 8;
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let release: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;

    let spawn_invocation = |method: &'static str, params: TypedSchemaValue| {
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(&component, &agent, method, params)
                .await
        })
    };
    let writer = spawn_invocation(
        "make_directories",
        data_value!(release.clone(), "w".to_string(), ROUNDS),
    );
    let lister = spawn_invocation(
        "list_directories",
        data_value!(release.clone(), "w".to_string(), ROUNDS),
    );
    wait_for_started(&executor, &agent_id, "make_directories", 1).await?;
    wait_for_started(&executor, &agent_id, "list_directories", 1).await?;
    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    let created: u64 = writer.await??.into_typed()?;
    let counts: Vec<u64> = lister.await??.into_typed()?;
    assert_eq!(created, ROUNDS);

    let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
    let lister_id = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
                PublicAgentInvocation::AgentMethodInvocation(call)
                    if call.method_name == "list_directories" =>
                {
                    Some(entry.oplog_index)
                }
                _ => None,
            },
            _ => None,
        })
        .expect("the listing started");
    let mut created_before = 0u64;
    let mut expected_counts = Vec::new();
    for entry in &oplog {
        let PublicOplogEntry::FilesystemOrderingPoint(point) = &entry.entry else {
            continue;
        };
        let invocation = oplog
            .iter()
            .find_map(|start| match &start.entry {
                PublicOplogEntry::Start(params) if start.oplog_index == point.anchor => {
                    Some(params.invocation_id.map(|invocation| invocation.anchor))
                }
                _ => None,
            })
            .expect("the anchor of an ordering point is a Start");
        if invocation == Some(lister_id) {
            expected_counts.push(created_before);
        } else {
            created_before += 1;
        }
    }
    assert_eq!(created_before, ROUNDS);
    assert_eq!(
        counts, expected_counts,
        "each listing counts the creations whose ordering points lie before its own"
    );

    let executor = executor.restart(Teardown::Drop).await?;
    let replayed: Vec<u64> = executor
        .invoke_and_await_typed(&component, &agent, "directory_counts", data_value!())
        .await?;
    assert_eq!(
        replayed, counts,
        "replay reaches the end with the same counts"
    );

    drop(executor);
    Ok(())
}

/// A Preview 2 call holds the whole instance, so its file effects take their places in the
/// filesystem order in the call itself. A grows a file one byte at a time with asynchronous
/// Preview 3 calls while B reads it in rounds through a Preview 2 input stream, polling a long
/// timer and the stream before each read: the stream is ready at once, and each read runs at its
/// own ordering point. Each round reads the length that A's ordering points before B's last read
/// of the round give, and a real restart replays B's lengths.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn preview2_stream_reads_beside_async_effects_replay_after_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const SIZE: u64 = 12;
    const ROUNDS: u64 = 6;
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let release: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;

    let spawn_invocation = |method: &'static str, params: TypedSchemaValue| {
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(&component, &agent, method, params)
                .await
        })
    };
    let grower = spawn_invocation(
        "grow_file",
        data_value!(release.clone(), "grown".to_string(), SIZE),
    );
    wait_for_started(&executor, &agent_id, "grow_file", 1).await?;
    let reader = spawn_invocation(
        "measure_file",
        data_value!(release.clone(), "grown".to_string(), ROUNDS),
    );
    wait_for_started(&executor, &agent_id, "measure_file", 1).await?;
    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    let grown: u64 = grower.await??.into_typed()?;
    let lengths: Vec<u64> = reader.await??.into_typed()?;
    assert_eq!(grown, SIZE);

    let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
    let invocation_of = |method: &str| {
        oplog
            .iter()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
                    PublicAgentInvocation::AgentMethodInvocation(call)
                        if call.method_name == method =>
                    {
                        Some(entry.oplog_index)
                    }
                    _ => None,
                },
                _ => None,
            })
            .expect("the invocation started")
    };
    let (grower_id, reader_id) = (invocation_of("grow_file"), invocation_of("measure_file"));
    // The grower's first ordering point creates the file; each later one adds a byte. The reader
    // has, per round, the ordering point of its `open-at`, then the reads of its stream, the last
    // of which reports the end of the file.
    let mut grower_points = 0u64;
    let mut reader_anchors: Vec<(OplogIndex, u64)> = Vec::new();
    for entry in &oplog {
        let PublicOplogEntry::FilesystemOrderingPoint(point) = &entry.entry else {
            continue;
        };
        let invocation = oplog
            .iter()
            .find_map(|start| match &start.entry {
                PublicOplogEntry::Start(params) if start.oplog_index == point.anchor => {
                    Some(params.invocation_id.map(|invocation| invocation.anchor))
                }
                _ => None,
            })
            .expect("the anchor of an ordering point is a Start");
        if invocation == Some(grower_id) {
            grower_points += 1;
        } else {
            assert_eq!(invocation, Some(reader_id));
            let size = grower_points.saturating_sub(1);
            match reader_anchors.last_mut() {
                Some((anchor, last_size)) if *anchor == point.anchor => *last_size = size,
                _ => reader_anchors.push((point.anchor, size)),
            }
        }
    }
    assert_eq!(grower_points, SIZE + 1);
    assert_eq!(reader_anchors.len() as u64, 2 * ROUNDS);
    let expected_lengths = reader_anchors
        .iter()
        .skip(1)
        .step_by(2)
        .map(|(_, size)| *size)
        .collect::<Vec<_>>();
    assert_eq!(
        lengths, expected_lengths,
        "each round reads the length that the ordering points before its last read give"
    );

    let points = oplog
        .iter()
        .filter(|entry| matches!(entry.entry, PublicOplogEntry::FilesystemOrderingPoint(_)))
        .count();

    let executor = executor.restart(Teardown::Drop).await?;
    let replayed: Vec<u64> = executor
        .invoke_and_await_typed(&component, &agent, "file_lengths", data_value!())
        .await?;
    assert_eq!(replayed, lengths, "replay reads the same lengths");
    let replayed_points = executor
        .get_oplog(&agent_id, OplogIndex::INITIAL)
        .await?
        .iter()
        .filter(|entry| matches!(entry.entry, PublicOplogEntry::FilesystemOrderingPoint(_)))
        .count();
    assert_eq!(
        replayed_points, points,
        "replay records no ordering point again"
    );

    drop(executor);
    Ok(())
}

/// A appends bytes one by one through a Preview 3 write stream while B reads the file through
/// Preview 3 read streams. Each write of A and each read of B is an ordering point, and each
/// write acknowledgement and read chunk reaches its guest at an ordering point of its own, so
/// every length B reads is the number of A's writes before B's last read of that round, and a
/// real restart replays B's lengths.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn preview3_stream_reads_and_writes_replay_in_their_recorded_order(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const SIZE: u64 = 12;
    const ROUNDS: u64 = 6;
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let release: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;

    let spawn_invocation = |method: &'static str, params: TypedSchemaValue| {
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(&component, &agent, method, params)
                .await
        })
    };
    let writer = spawn_invocation(
        "append_bytes",
        data_value!(release.clone(), "appended".to_string(), SIZE),
    );
    wait_for_started(&executor, &agent_id, "append_bytes", 1).await?;
    let reader = spawn_invocation(
        "read_lengths",
        data_value!(release.clone(), "appended".to_string(), ROUNDS),
    );
    wait_for_started(&executor, &agent_id, "read_lengths", 1).await?;
    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    let written: u64 = writer.await??.into_typed()?;
    let lengths: Vec<u64> = reader.await??.into_typed()?;
    assert_eq!(written, SIZE);

    let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
    let invocation_of = |method: &str| {
        oplog
            .iter()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
                    PublicAgentInvocation::AgentMethodInvocation(call)
                        if call.method_name == method =>
                    {
                        Some(entry.oplog_index)
                    }
                    _ => None,
                },
                _ => None,
            })
            .expect("the invocation started")
    };
    let (writer_id, reader_id) = (invocation_of("append_bytes"), invocation_of("read_lengths"));
    // The writer's stream has, per byte, the ordering point of its write (even) and of its
    // acknowledgement (odd), then the release of its result. The reader has, per round, the
    // ordering point of its `open-at`, then those of its stream: the first read at 0, each later
    // read at an odd point, and the release of each read after it.
    let mut writer_anchors: Vec<(OplogIndex, u64)> = Vec::new();
    let mut written_bytes = 0u64;
    let mut reader_anchors: Vec<(OplogIndex, u64)> = Vec::new();
    for entry in &oplog {
        let PublicOplogEntry::FilesystemOrderingPoint(point) = &entry.entry else {
            continue;
        };
        let invocation = oplog
            .iter()
            .find_map(|start| match &start.entry {
                PublicOplogEntry::Start(params) if start.oplog_index == point.anchor => {
                    Some(params.invocation_id.map(|invocation| invocation.anchor))
                }
                _ => None,
            })
            .expect("the anchor of an ordering point is a Start");
        if invocation == Some(writer_id) {
            match writer_anchors.last_mut() {
                Some((anchor, count)) if *anchor == point.anchor => *count += 1,
                _ => writer_anchors.push((point.anchor, 1)),
            }
            if writer_anchors.len() == 2 && point.point % 2 == 0 && point.point < 2 * SIZE {
                written_bytes += 1;
            }
        } else {
            assert_eq!(invocation, Some(reader_id));
            let is_read = point.point == 0 || point.point % 2 == 1;
            match reader_anchors.last_mut() {
                Some((anchor, size)) if *anchor == point.anchor => {
                    if is_read {
                        *size = written_bytes;
                    }
                }
                _ => reader_anchors.push((point.anchor, written_bytes)),
            }
        }
    }
    assert_eq!(
        writer_anchors
            .iter()
            .map(|(_, count)| *count)
            .collect::<Vec<_>>(),
        vec![1, 2 * SIZE + 1],
        "the writer's create, and its stream's writes, acknowledgements and result"
    );
    assert_eq!(reader_anchors.len() as u64, 2 * ROUNDS);
    let expected_lengths = reader_anchors
        .iter()
        .skip(1)
        .step_by(2)
        .map(|(_, size)| *size)
        .collect::<Vec<_>>();
    assert_eq!(
        lengths, expected_lengths,
        "each round reads the length that the writes before its last read give"
    );

    let points = oplog
        .iter()
        .filter(|entry| matches!(entry.entry, PublicOplogEntry::FilesystemOrderingPoint(_)))
        .count();

    let executor = executor.restart(Teardown::Drop).await?;
    let replayed: Vec<u64> = executor
        .invoke_and_await_typed(&component, &agent, "file_lengths", data_value!())
        .await?;
    assert_eq!(replayed, lengths, "replay reads the same lengths");
    let replayed_points = executor
        .get_oplog(&agent_id, OplogIndex::INITIAL)
        .await?
        .iter()
        .filter(|entry| matches!(entry.entry, PublicOplogEntry::FilesystemOrderingPoint(_)))
        .count();
    assert_eq!(
        replayed_points, points,
        "replay records no ordering point again"
    );

    drop(executor);
    Ok(())
}

/// A real restart while A holds open file streams: A writes half of its bytes through a
/// Preview 2 and a Preview 3 write stream, reads them back through a Preview 2 and a Preview 3
/// read stream, and waits for a promise with all four streams open. Replay reopens the streams
/// and hands A over to the invocation loop with them open, so B returns before A is released.
/// After the release A writes and reads the rest through the same streams, both files hold
/// every byte once, each read stream read every byte, and a second restart replays the
/// finished A.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_recovered_invocation_keeps_writing_through_its_open_file_streams(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const HALF: u64 = 8;
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let release: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;
    let key = IdempotencyKey::fresh();
    let params = || data_value!(release.clone(), "handover".to_string(), HALF);
    executor
        .invoke_agent_with_key(&component, &agent, &key, "write_across_release", params())
        .await?;
    // A waits for the release once its promise wait is committed.
    poll_until(
        Duration::from_secs(30),
        Duration::from_millis(50),
        "the promise wait of the writer",
        || async {
            executor.commit_oplog(&agent_id.agent_id).await?;
            let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
            Ok(
                if oplog.iter().any(|entry| {
                    matches!(
                        &entry.entry,
                        PublicOplogEntry::Start(parameters)
                            if parameters.function_name == "golem::api::get_promise_result"
                    )
                }) {
                    Ok(())
                } else {
                    Err("no promise wait".to_string())
                },
            )
        },
    )
    .await?;

    let executor = executor.restart(Teardown::Drop).await?;

    let total: u64 = within(
        SETTLE_TIMEOUT,
        "a new invocation, which must not wait for the recovered writer",
        executor.invoke_and_await_typed(&component, &agent, "total", data_value!()),
    )
    .await??;
    assert_eq!(total, 0);

    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    let sizes = executor
        .invoke_and_await_agent_with_key(&component, &agent, &key, "write_across_release", params())
        .await?
        .into_typed::<Vec<u64>>()?;
    assert_eq!(sizes, vec![2 * HALF; 4]);

    let writers = method_invocations(&executor, &agent_id, "write_across_release").await?;
    let totals = method_invocations(&executor, &agent_id, "total").await?;
    assert_eq!(writers.len(), 1);
    assert_eq!(totals.len(), 1);
    let (_, w_started, w_finished) = writers[0].clone();
    let (_, t_started, t_finished) = totals[0].clone();
    let (w_finished, t_finished) = (
        w_finished.expect("the writer finished"),
        t_finished.expect("total finished"),
    );
    assert!(
        w_started < t_started && t_finished < w_finished,
        "total runs inside the writer: writer {w_started}..{w_finished}, total {t_started}..{t_finished}"
    );
    let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Error(_))),
        "the writer never failed"
    );

    let executor = executor.restart(Teardown::Drop).await?;
    let replayed = executor
        .invoke_and_await_agent_with_key(&component, &agent, &key, "write_across_release", params())
        .await?
        .into_typed::<Vec<u64>>()?;
    assert_eq!(replayed, sizes);
    let total: u64 = executor
        .invoke_and_await_typed(&component, &agent, "total", data_value!())
        .await?;
    assert_eq!(total, 0);
    let ordering_points = |oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex]| {
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::FilesystemOrderingPoint(_)))
            .count()
    };
    let after = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        ordering_points(&after),
        ordering_points(&oplog),
        "the replay of the finished writer records no ordering point again"
    );
    assert!(
        !after
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
    );

    drop(executor);
    Ok(())
}

/// A real restart while A waits: replay hands A over to the invocation loop, still waiting on
/// its promise, so B starts, runs and returns while A waits after the restart too. A then
/// finishes with the result the restarted agent records, and both additions count once.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_recovered_invocation_keeps_waiting_while_a_new_one_runs(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let release: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;

    let first_key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &first_key,
            "observe_when_released",
            data_value!(Some(release.clone()), 1u64),
        )
        .await?;
    poll_until(
        Duration::from_secs(30),
        Duration::from_millis(50),
        "the start of the first invocation",
        || async {
            Ok(
                if observed_invocations(&executor, &agent_id).await?.is_empty() {
                    Err("no observed invocation".to_string())
                } else {
                    Ok(())
                },
            )
        },
    )
    .await?;

    let executor = executor.restart(Teardown::Drop).await?;

    // B must not wait for the recovered A: A's promise is completed only after B returned.
    let second: String = within(
        SETTLE_TIMEOUT,
        "the second invocation, which must not wait for the recovered first one",
        executor.invoke_and_await_typed(
            &component,
            &agent,
            "observe_when_released",
            data_value!(Option::<PromiseId>::None, 2u64),
        ),
    )
    .await??;

    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    let first = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &first_key,
            "observe_when_released",
            data_value!(Some(release), 1u64),
        )
        .await?
        .into_typed::<String>()?;

    let invocations = observed_invocations(&executor, &agent_id).await?;
    assert_eq!(invocations.len(), 2);
    let (a_id, a_started, a_finished) = invocations[0].clone();
    let (b_id, b_started, b_finished) = invocations[1].clone();
    let (a_finished, b_finished) = (
        a_finished.expect("the first invocation finished"),
        b_finished.expect("the second invocation finished"),
    );
    assert!(
        a_started < b_started && b_started < b_finished && b_finished < a_finished,
        "B starts and finishes inside A: A {a_started}..{a_finished}, B {b_started}..{b_finished}"
    );
    assert_eq!(first.split_once(' ').expect("id and caller").0, a_id);
    assert_eq!(second.split_once(' ').expect("id and caller").0, b_id);
    let total: u64 = executor
        .invoke_and_await_typed(&component, &agent, "total", data_value!())
        .await?;
    let additions: Vec<u64> = executor
        .invoke_and_await_typed(&component, &agent, "additions", data_value!())
        .await?;
    assert_eq!(total, 3);
    assert_eq!(additions, vec![2, 1]);

    drop(executor);
    Ok(())
}

/// Waits until `count` invocations of `method` started.
async fn wait_for_started(
    executor: &impl TestDsl,
    agent_id: &OwnedAgentId,
    method: &str,
    count: usize,
) -> anyhow::Result<()> {
    poll_until(
        Duration::from_secs(30),
        Duration::from_millis(50),
        format!("{count} started invocations of {method}"),
        || async {
            let started = method_invocations(executor, agent_id, method).await?.len();
            Ok(if started < count {
                Err(format!("{started} started"))
            } else {
                Ok(())
            })
        },
    )
    .await
}

/// The running bound: with `max_running_invocations_per_agent = 2`, a third invocation stays
/// pending while A and B wait, and starts only after A ended.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_third_invocation_waits_for_a_free_running_slot(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.limits.max_running_invocations_per_agent = NonZeroUsize::new(2).unwrap();
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let release_a: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;
    let release_b: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;

    let (key_a, key_b, key_c) = (
        IdempotencyKey::fresh(),
        IdempotencyKey::fresh(),
        IdempotencyKey::fresh(),
    );
    for (key, release, amount) in [
        (&key_a, Some(release_a.clone()), 1u64),
        (&key_b, Some(release_b.clone()), 2u64),
        (&key_c, None, 4u64),
    ] {
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                key,
                "observe_when_released",
                data_value!(release, amount),
            )
            .await?;
    }
    wait_for_started(&executor, &agent_id, "observe_when_released", 2).await?;

    executor
        .complete_promise(&component.environment_id, &release_a, vec![1])
        .await?;
    executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key_c,
            "observe_when_released",
            data_value!(Option::<PromiseId>::None, 4u64),
        )
        .await?;
    executor
        .complete_promise(&component.environment_id, &release_b, vec![1])
        .await?;
    executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key_b,
            "observe_when_released",
            data_value!(Some(release_b), 2u64),
        )
        .await?;

    let invocations = observed_invocations(&executor, &agent_id).await?;
    assert_eq!(invocations.len(), 3);
    let finished = |index: usize| invocations[index].2.expect("the invocation finished");
    let (a_finished, b_started, b_finished, c_started) =
        (finished(0), invocations[1].1, finished(1), invocations[2].1);
    assert!(
        a_finished < c_started && b_started < c_started && c_started < b_finished,
        "C starts after A ended and while B waits: A finished {a_finished}, B {b_started}..{b_finished}, C started {c_started}"
    );
    let additions: Vec<u64> = executor
        .invoke_and_await_typed(&component, &agent, "additions", data_value!())
        .await?;
    assert_eq!(additions, vec![1, 4, 2]);

    drop(executor);
    Ok(())
}

/// A real restart while A and B both wait: replay hands both over, each finishes once with its
/// own addition after its promise is completed, and the next invocation sees both.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn two_recovered_invocations_finish_once_each(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let release_a: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;
    let release_b: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;
    let (key_a, key_b) = (IdempotencyKey::fresh(), IdempotencyKey::fresh());
    for (key, release, amount) in [(&key_a, &release_a, 1u64), (&key_b, &release_b, 2u64)] {
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                key,
                "observe_when_released",
                data_value!(Some(release.clone()), amount),
            )
            .await?;
    }
    wait_for_started(&executor, &agent_id, "observe_when_released", 2).await?;

    let executor = executor.restart(Teardown::Drop).await?;

    // B's promise first: completion order differs from start order.
    for (key, release, amount) in [(&key_b, &release_b, 2u64), (&key_a, &release_a, 1u64)] {
        executor
            .complete_promise(&component.environment_id, release, vec![1])
            .await?;
        executor
            .invoke_and_await_agent_with_key(
                &component,
                &agent,
                key,
                "observe_when_released",
                data_value!(Some(release.clone()), amount),
            )
            .await?;
    }

    let additions: Vec<u64> = executor
        .invoke_and_await_typed(&component, &agent, "additions", data_value!())
        .await?;
    assert_eq!(additions, vec![2, 1]);
    assert_each_invocation_finished_once(&executor, &agent_id).await?;

    // A second restart replays the interleaved history: the same additions in the same order,
    // and no invocation finishes again.
    let executor = executor.restart(Teardown::Drop).await?;
    let replayed: Vec<u64> = executor
        .invoke_and_await_typed(&component, &agent, "additions", data_value!())
        .await?;
    assert_eq!(replayed, additions);
    assert_each_invocation_finished_once(&executor, &agent_id).await?;

    drop(executor);
    Ok(())
}

async fn assert_each_invocation_finished_once(
    executor: &TestWorkerExecutor,
    agent_id: &OwnedAgentId,
) -> anyhow::Result<()> {
    let oplog = executor.get_oplog(agent_id, OplogIndex::INITIAL).await?;
    let ids: Vec<String> = observed_invocations(executor, agent_id)
        .await?
        .into_iter()
        .map(|(id, ..)| id)
        .collect();
    each_invocation_finished_once(&oplog, agent_id, &ids).check();
    Ok(())
}

/// Each invocation in `ids`, as the guest reports it (`<agent uuid>.<id>`), has exactly one
/// `AgentInvocationFinished`.
fn each_invocation_finished_once<'a>(
    oplog: &'a [PublicOplogEntryWithIndex],
    agent_id: &OwnedAgentId,
    ids: &[String],
) -> OplogRules<'a> {
    ids.iter().fold(OplogRules::of(oplog), |rules, id| {
        let agent = agent_id.agent_id.to_string();
        let id = id.clone();
        rules.count(
            format!("AgentInvocationFinished of {id}"),
            Count::exactly(1),
            move |entry| {
                matches!(
                    entry,
                    PublicOplogEntry::AgentInvocationFinished(params)
                        if format!("{agent}.{}", params.invocation_id) == id
                )
            },
        )
    })
}

/// Overlapping invocations change named retry policies, released in reverse start order: A sets
/// `tally-a` and B sets `tally-b`; then C removes `tally-a` and D sets `tally-c`, and the
/// executor restarts while C and D wait. Replay hands each recorded change to the invocation
/// that made it, so the restarted agent has the same policies, and every change names the
/// invocation that made it.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn retry_policy_changes_of_overlapping_invocations_survive_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const SET: &str = "set_policy_when_released";
    const REMOVE: &str = "remove_policy_when_released";
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let mut releases = Vec::new();
    for _ in 0..4 {
        let release: PromiseId = executor
            .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
            .await?;
        releases.push(release);
    }
    let changes = [
        (SET, "tally-a", IdempotencyKey::fresh()),
        (SET, "tally-b", IdempotencyKey::fresh()),
        (REMOVE, "tally-a", IdempotencyKey::fresh()),
        (SET, "tally-c", IdempotencyKey::fresh()),
    ];
    let send = async |executor: &TestWorkerExecutor, index: usize| -> anyhow::Result<()> {
        let (method, name, key) = &changes[index];
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                key,
                method,
                data_value!(releases[index].clone(), name.to_string()),
            )
            .await?;
        Ok(())
    };
    let release_and_await =
        async |executor: &TestWorkerExecutor, index: usize| -> anyhow::Result<()> {
            let (method, name, key) = &changes[index];
            executor
                .complete_promise(&component.environment_id, &releases[index], vec![1])
                .await?;
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &agent,
                    key,
                    method,
                    data_value!(releases[index].clone(), name.to_string()),
                )
                .await?;
            Ok(())
        };

    send(&executor, 0).await?;
    send(&executor, 1).await?;
    wait_for_started(&executor, &agent_id, SET, 2).await?;
    release_and_await(&executor, 1).await?;
    release_and_await(&executor, 0).await?;
    send(&executor, 2).await?;
    send(&executor, 3).await?;
    wait_for_started(&executor, &agent_id, REMOVE, 1).await?;
    wait_for_started(&executor, &agent_id, SET, 3).await?;

    let executor = executor.restart(Teardown::Drop).await?;
    release_and_await(&executor, 3).await?;
    release_and_await(&executor, 2).await?;

    let names: Vec<String> = executor
        .invoke_and_await_typed(&component, &agent, "policy_names", data_value!())
        .await?;
    assert_eq!(
        names
            .into_iter()
            .filter(|name| name.starts_with("tally-"))
            .collect::<Vec<_>>(),
        vec!["tally-b".to_string(), "tally-c".to_string()]
    );

    // Each change names the invocation that made it: its `AgentInvocationStarted`.
    let set_starts = method_invocations(&executor, &agent_id, SET).await?;
    let remove_starts = method_invocations(&executor, &agent_id, REMOVE).await?;
    let started_at = |method: &str, nth: usize| match method {
        SET => set_starts[nth].1,
        _ => remove_starts[nth].1,
    };
    let expected = [
        ("set", "tally-a", started_at(SET, 0)),
        ("set", "tally-b", started_at(SET, 1)),
        ("remove", "tally-a", started_at(REMOVE, 0)),
        ("set", "tally-c", started_at(SET, 2)),
    ];
    let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
    let mut recorded = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::SetRetryPolicy(params)
                if params.policy.name.starts_with("tally-") =>
            {
                Some(("set", params.policy.name.as_str(), params.invocation_id))
            }
            PublicOplogEntry::RemoveRetryPolicy(params) if params.name.starts_with("tally-") => {
                Some(("remove", params.name.as_str(), params.invocation_id))
            }
            _ => None,
        })
        .map(|(kind, name, invocation_id)| (kind, name, invocation_id.map(|id| id.anchor)))
        .collect::<Vec<_>>();
    recorded.sort_by_key(|(kind, name, _)| (*kind, *name));
    let mut expected = expected
        .into_iter()
        .map(|(kind, name, start)| (kind, name, Some(start)))
        .collect::<Vec<_>>();
    expected.sort_by_key(|(kind, name, _)| (*kind, *name));
    assert_eq!(
        recorded, expected,
        "each change names the invocation that made it"
    );

    drop(executor);
    Ok(())
}

/// How an automatic update changes the `serial` flag of an agent type.
#[derive(Clone, Copy, Debug)]
enum SerialFlip {
    /// Serial before the update and `serial = false` after it (`OverlapFlipTest`).
    ToOverlapping,
    /// `serial = false` before the update and serial after it (`OverlapFlipBackTest`).
    ToSerial,
}

/// An automatic update changes the `serial` flag both ways. The update loads the snapshot of
/// the old revision (snapshot-assisted), A and B start on the new revision, and the executor
/// restarts while A waits: replay starts on the old revision and switches at the
/// `SuccessfulUpdate`, which the read of A's start consumes. After the restart, both
/// invocations finish once each, overlapping only when the new revision is not serial.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn invocations_overlap_after_an_update_and_a_restart_when_the_new_revision_is_not_serial(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    serial_flip_survives_a_restart(
        last_unique_id,
        deps,
        agent_update_v1,
        SerialFlip::ToOverlapping,
    )
    .await
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn invocations_stay_serial_after_an_update_and_a_restart_when_the_new_revision_is_serial(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    serial_flip_survives_a_restart(last_unique_id, deps, agent_update_v1, SerialFlip::ToSerial)
        .await
}

async fn serial_flip_survives_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    flip: SerialFlip,
) -> anyhow::Result<()> {
    // Three finished invocations take the snapshot that the update loads.
    let snapshots = SnapshotPolicy::EveryNInvocation { count: 3 };
    let context = TestContext::new(last_unique_id);
    let executor =
        start_with_local_resume_and_snapshot_policy(deps, &context, snapshots.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent = match flip {
        SerialFlip::ToOverlapping => agent_key!("OverlapFlipTest"),
        SerialFlip::ToSerial => agent_key!("OverlapFlipBackTest"),
    };
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let release_a: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;
    let release_b: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;
    let _: u64 = executor
        .invoke_and_await_typed(
            &component,
            &agent,
            "add_when_released",
            data_value!(None::<PromiseId>, 1u64),
        )
        .await?;
    executor
        .wait_for_snapshot_after(&agent_id, OplogIndex::INITIAL, Duration::from_secs(30))
        .await?;

    let updated = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&agent_id, updated.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&agent_id, updated.revision, Duration::from_secs(30))
        .await?;
    let (key_a, key_b) = (IdempotencyKey::fresh(), IdempotencyKey::fresh());
    for (key, release, amount) in [(&key_a, &release_a, 3u64), (&key_b, &release_b, 4u64)] {
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                key,
                "add_when_released",
                data_value!(Some(release.clone()), amount),
            )
            .await?;
    }
    let started_before_restart = match flip {
        SerialFlip::ToOverlapping => 2,
        SerialFlip::ToSerial => 1,
    };
    wait_for_started(
        &executor,
        &agent_id,
        "add_when_released",
        1 + started_before_restart,
    )
    .await?;

    drop(executor);
    let executor = start_with_local_resume_and_snapshot_policy(deps, &context, snapshots).await?;

    // B's promise first: on the overlapping revision B finishes while A still waits.
    let order = match flip {
        SerialFlip::ToOverlapping => [(&key_b, &release_b, 4u64), (&key_a, &release_a, 3u64)],
        SerialFlip::ToSerial => [(&key_a, &release_a, 3u64), (&key_b, &release_b, 4u64)],
    };
    for (key, release, amount) in order {
        executor
            .complete_promise(&component.environment_id, release, vec![1])
            .await?;
        executor
            .invoke_and_await_agent_with_key(
                &component,
                &agent,
                key,
                "add_when_released",
                data_value!(Some(release.clone()), amount),
            )
            .await?;
    }

    let additions: Vec<u64> = executor
        .invoke_and_await_typed(&component, &agent, "additions", data_value!())
        .await?;
    let invocations = method_invocations(&executor, &agent_id, "add_when_released").await?;
    let [
        _,
        (_, a_started, Some(a_finished)),
        (_, b_started, Some(b_finished)),
    ] = invocations.as_slice()
    else {
        anyhow::bail!("three finished invocations of add_when_released: {invocations:?}");
    };
    match flip {
        SerialFlip::ToOverlapping => {
            assert_eq!(additions, vec![1, 4, 3]);
            assert!(
                b_started < a_finished && b_finished < a_finished,
                "B starts and finishes while A waits"
            );
        }
        SerialFlip::ToSerial => {
            assert_eq!(additions, vec![1, 3, 4]);
            assert!(a_finished < b_started, "B starts only after A finished");
        }
    }
    assert!(a_started < b_started);

    drop(executor);
    Ok(())
}

/// The serial gate on an explicit serial agent: `Tally` has `serial = true`, so B starts only after A
/// ended, even though A waits on a promise.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_serial_agent_starts_the_next_invocation_after_the_first_ends(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("Tally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let release: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;
    let (key_a, key_b) = (IdempotencyKey::fresh(), IdempotencyKey::fresh());
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &key_a,
            "add_when_released",
            data_value!(Some(release.clone()), 1u64),
        )
        .await?;
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &key_b,
            "add_when_released",
            data_value!(Option::<PromiseId>::None, 2u64),
        )
        .await?;
    wait_for_started(&executor, &agent_id, "add_when_released", 1).await?;

    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    let second: u64 = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key_b,
            "add_when_released",
            data_value!(Option::<PromiseId>::None, 2u64),
        )
        .await?
        .into_typed()?;
    assert_eq!(second, 3, "B ran after A added its amount");

    let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
    let position = |matches: &dyn Fn(&PublicOplogEntry) -> bool| {
        oplog
            .iter()
            .filter(|entry| matches(&entry.entry))
            .map(|entry| entry.oplog_index)
            .collect::<Vec<_>>()
    };
    let started = position(&|entry| {
        matches!(entry, PublicOplogEntry::AgentInvocationStarted(params)
            if matches!(&params.invocation, PublicAgentInvocation::AgentMethodInvocation(call)
                if call.method_name == "add_when_released"))
    });
    let settled = position(&|entry| matches!(entry, PublicOplogEntry::AgentInvocationSettled(_)));
    assert_eq!(started.len(), 2);
    assert!(
        settled
            .iter()
            .any(|index| started[0] < *index && *index < started[1]),
        "B starts after A settled: started {started:?}, settled {settled:?}"
    );

    drop(executor);
    Ok(())
}

/// Both invocations wait on long timers, so the agent suspends and unloads. A call that arrives
/// while it is suspended loads it and returns without waiting for the timers. The agent wakes at
/// the earlier deadline and each invocation resumes its own wait.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn two_invocations_on_long_timers_suspend_and_both_resume(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let started = tokio::time::Instant::now();
    let (key_a, key_b) = (IdempotencyKey::fresh(), IdempotencyKey::fresh());
    // B's deadline is the later one, but B starts first.
    for (key, secs, amount) in [(&key_b, 20u64, 2u64), (&key_a, 12u64, 1u64)] {
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                key,
                "add_after_sleep",
                data_value!(secs, amount),
            )
            .await?;
    }
    wait_for_started(&executor, &agent_id, "add_after_sleep", 2).await?;
    executor
        .wait_for_status(&agent_id, AgentStatus::Suspended, Duration::from_secs(15))
        .await?;
    within(
        Duration::from_secs(5),
        "the suspended agent to unload",
        async {
            while executor.worker_is_loaded(&agent_id).await {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        },
    )
    .await?;
    anyhow::ensure!(
        started.elapsed() < Duration::from_secs(12),
        "the agent suspended only after the earlier deadline"
    );

    let total: u64 = within(
        Duration::from_secs(10),
        "a call to the suspended agent, which must not wait for the timers",
        executor.invoke_and_await_typed(&component, &agent, "total", data_value!()),
    )
    .await??;
    assert_eq!(total, 0);

    let a: u64 = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key_a,
            "add_after_sleep",
            data_value!(12u64, 1u64),
        )
        .await?
        .into_typed()?;
    let b: u64 = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key_b,
            "add_after_sleep",
            data_value!(20u64, 2u64),
        )
        .await?
        .into_typed()?;
    assert_eq!((a, b), (1, 3));
    assert!(started.elapsed() >= Duration::from_secs(20));
    let additions: Vec<u64> = executor
        .invoke_and_await_typed(&component, &agent, "additions", data_value!())
        .await?;
    assert_eq!(additions, vec![1, 2]);

    drop(executor);
    Ok(())
}

/// A trap in B stops every running invocation: A, which waits on a promise, ends with B's trap
/// too, instead of running on or waiting for ever, without B's stderr. The `Error` of the trap
/// names B, whose code trapped, and the agent fails.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_trap_in_one_invocation_stops_every_running_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let release: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;
    let a = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        async move {
            executor
                .invoke_and_await_agent(
                    &component,
                    &agent,
                    "add_when_released",
                    data_value!(Some(release), 1u64),
                )
                .await
        }
    });
    wait_for_started(&executor, &agent_id, "add_when_released", 1).await?;

    let b = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "trap_when_released",
            data_value!(Option::<PromiseId>::None),
        )
        .await
        .expect_err("B traps");
    assert!(
        b.to_string().contains("trap_when_released traps"),
        "B gets its trap: {b}"
    );
    let a = within(SETTLE_TIMEOUT, "the result of A after B's trap", a)
        .await??
        .expect_err("B's trap stops A");
    assert!(
        a.to_string().contains("trap_when_released::"),
        "A gets B's trap: {a}"
    );
    assert!(
        !a.to_string().contains("trap_when_released traps"),
        "A gets none of B's stderr: {a}"
    );

    let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
    let started = |method: &str| {
        oplog
            .iter()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
                    PublicAgentInvocation::AgentMethodInvocation(call)
                        if call.method_name == method =>
                    {
                        Some((call.invocation_id, entry.oplog_index))
                    }
                    _ => None,
                },
                _ => None,
            })
            .expect("the invocation started")
    };
    let (_, a_started) = started("add_when_released");
    let (b_invocation, _) = started("trap_when_released");
    // The trap names B, and the agent retries from the start of the oldest invocation, A.
    let errors = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Error(params) => Some((params.invocation_id, params.retry_from)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(errors, vec![(Some(b_invocation), a_started)]);
    let metadata = executor.get_worker_metadata(&agent_id).await?;
    assert_eq!(metadata.status, AgentStatus::Failed);

    drop(executor);
    Ok(())
}

/// The failure that B's trap returns, after C ran while B waited and wrote `lines` lines of
/// stderr. The retry policy gives up at B's first trap.
async fn trap_after_concurrent_stderr(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    agent_sdk_rust: &PrecompiledComponent,
    lines: u32,
) -> anyhow::Result<String> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| config.retry.max_attempts = 1)),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let release: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;
    let b = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        let release = release.clone();
        async move {
            executor
                .invoke_and_await_agent(
                    &component,
                    &agent,
                    "trap_when_released",
                    data_value!(Some(release)),
                )
                .await
        }
    });
    wait_for_started(&executor, &agent_id, "trap_when_released", 1).await?;

    let written: u32 = executor
        .invoke_and_await_typed(&component, &agent, "write_stderr", data_value!(lines))
        .await?;
    assert_eq!(written, lines);
    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    let failure = within(SETTLE_TIMEOUT, "the failure of B", b)
        .await??
        .expect_err("B traps");

    drop(executor);
    Ok(failure.to_string())
}

/// B's trap returns its own stderr and none of C's, which ran while B waited: C started after B,
/// and 200 lines also evict the starts of both invocations from the bounded event history.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_trap_returns_no_stderr_of_a_concurrent_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for lines in [20, 200] {
        let failure =
            trap_after_concurrent_stderr(deps, last_unique_id, agent_sdk_rust, lines).await?;
        assert!(
            !failure.contains("write_stderr line"),
            "{lines} lines: B's failure carries C's stderr: {failure}"
        );
        assert!(
            failure.contains("trap_when_released traps"),
            "{lines} lines: B's failure carries its own stderr: {failure}"
        );
    }
    Ok(())
}

/// An interrupt while A and B both wait stops both: each waiter gets the interrupt.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn an_interrupt_stops_every_running_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let release: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;
    let waiters = [1u64, 2u64].map(|amount| {
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        let release = release.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(
                    &component,
                    &agent,
                    "add_when_released",
                    data_value!(Some(release), amount),
                )
                .await
        })
    });
    wait_for_started(&executor, &agent_id, "add_when_released", 2).await?;

    executor.interrupt(&agent_id).await?;
    for (amount, waiter) in [1u64, 2u64].into_iter().zip(waiters) {
        let result = within(
            SETTLE_TIMEOUT,
            format!("the result of invocation {amount} after the interrupt"),
            waiter,
        )
        .await??;
        let error = result.expect_err("the interrupt stops the invocation");
        assert!(
            error.to_string().contains("Interrupted via the Golem API"),
            "invocation {amount} gets the interrupt: {error}"
        );
    }

    drop(executor);
    Ok(())
}

/// An interrupt reaches invocations that wait only on in-guest state, where no host call and no
/// wasm execution can see it.
#[test]
#[timeout("120s")]
async fn an_interrupt_stops_invocations_that_wait_on_in_guest_state(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let waiters = [1u64, 2u64].map(|amount| {
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(&component, &agent, "wait_local", data_value!(amount))
                .await
        })
    });
    wait_for_started(&executor, &agent_id, "wait_local", 2).await?;

    within(
        Duration::from_secs(20),
        "the interrupt to complete",
        executor.interrupt(&agent_id),
    )
    .await??;
    for (amount, waiter) in [1u64, 2u64].into_iter().zip(waiters) {
        let result = within(
            SETTLE_TIMEOUT,
            format!("the result of invocation {amount} after the interrupt"),
            waiter,
        )
        .await??;
        let error = result.expect_err("the interrupt stops the invocation");
        assert!(
            error.to_string().contains("Interrupted via the Golem API"),
            "invocation {amount} gets the interrupt: {error}"
        );
    }

    drop(executor);
    Ok(())
}

/// An HTTP server that holds the response to its first request until `release` is notified.
struct HeldHttpServer {
    url: String,
    /// Notified once the server has read the request.
    received: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

async fn start_held_http_server() -> anyhow::Result<HeldHttpServer> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let received = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    tokio::spawn({
        let received = received.clone();
        let release = release.clone();
        async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut request = Vec::new();
            let mut buffer = [0u8; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                match stream.read(&mut buffer).await {
                    Ok(0) | Err(_) => return,
                    Ok(read) => request.extend_from_slice(&buffer[..read]),
                }
            }
            received.notify_one();
            release.notified().await;
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await;
        }
    });
    Ok(HeldHttpServer {
        url: format!("http://127.0.0.1:{port}/"),
        received,
        release,
    })
}

/// A waits on a long timer, which alone would suspend the agent, while B's HTTP request is in
/// flight. B's active request keeps the agent loaded and running; once B returns, A's wait
/// suspends the agent, and A resumes at its deadline.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn an_active_invocation_keeps_the_agent_from_suspending(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.suspend.suspend_after = Duration::from_secs(1);
                config.suspend.wait_suspend_grace = Duration::from_millis(200);
                config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let server = start_held_http_server().await?;
    let received = server.received.notified();
    let (key_a, key_b) = (IdempotencyKey::fresh(), IdempotencyKey::fresh());
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &key_a,
            "add_after_sleep",
            data_value!(10u64, 1u64),
        )
        .await?;
    wait_for_started(&executor, &agent_id, "add_after_sleep", 1).await?;
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &key_b,
            "add_after_http",
            data_value!(server.url.clone(), 2u64),
        )
        .await?;
    within(SETTLE_TIMEOUT, "B's request", received).await?;

    // A alone on its timer may suspend the agent before B starts; count only later suspensions.
    let suspensions = || async {
        anyhow::Ok(
            executor
                .get_oplog(&agent_id, OplogIndex::INITIAL)
                .await?
                .iter()
                .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Suspend(_)))
                .count(),
        )
    };
    let suspended_before = suspensions().await?;
    let loads = executor.instance_load_count(&agent_id.agent_id);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        assert!(executor.worker_is_loaded(&agent_id).await);
        assert_eq!(
            executor.get_worker_metadata(&agent_id).await?.status,
            AgentStatus::Running
        );
        assert_eq!(
            suspensions().await?,
            suspended_before,
            "the agent suspended while B's request was in flight"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(executor.instance_load_count(&agent_id.agent_id), loads);

    server.release.notify_one();
    let b: u64 = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key_b,
            "add_after_http",
            data_value!(server.url.clone(), 2u64),
        )
        .await?
        .into_typed()?;
    assert_eq!(b, 2);
    executor
        .wait_for_status(&agent_id, AgentStatus::Suspended, Duration::from_secs(5))
        .await?;
    let a: u64 = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key_a,
            "add_after_sleep",
            data_value!(10u64, 1u64),
        )
        .await?
        .into_typed()?;
    assert_eq!(a, 3);
    assert!(executor.instance_load_count(&agent_id.agent_id) > loads);

    drop(executor);
    Ok(())
}

/// B's HTTP request fails, and B waits out a long retry backoff inside the call. A starts,
/// runs and returns meanwhile; B then sends again under the same `Start` and returns. Only B
/// retries: the failures are in-function retries, not traps of the agent.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_sibling_runs_while_an_invocation_waits_out_a_retry_backoff(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        crate::background_work::trap_retry_overrides(Duration::from_secs(5)),
    )
    .await?;
    let server = crate::background_work::start_flaky_http_server(1).await;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let key_b = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &key_b,
            "add_after_http",
            data_value!(server.url.clone(), 2u64),
        )
        .await?;
    within(SETTLE_TIMEOUT, "B's first request", async {
        while server.connections.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;

    let a: u64 = within(
        Duration::from_secs(3),
        "A, which must not wait for B's retry backoff",
        executor.invoke_and_await_typed(
            &component,
            &agent,
            "add_when_released",
            data_value!(Option::<PromiseId>::None, 1u64),
        ),
    )
    .await??;
    assert_eq!(a, 1);
    assert_eq!(
        server.connections.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "B is still in its backoff when A returns"
    );

    let b: u64 = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key_b,
            "add_after_http",
            data_value!(server.url.clone(), 2u64),
        )
        .await?
        .into_typed()?;
    assert_eq!(b, 3);
    assert_eq!(
        server.connections.load(std::sync::atomic::Ordering::SeqCst),
        2
    );
    let errors = executor
        .get_oplog(&agent_id, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .filter_map(|entry| match entry.entry {
            PublicOplogEntry::Error(params) => Some(params),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].error.contains("in-function retry") && errors[0].retry_at.is_some(),
        "the failure is an in-function retry of B's request: {errors:?}"
    );

    drop(executor);
    Ok(())
}

/// Asserts that `inner` started after `outer` started and finished before `outer` finished, each
/// given as the `AgentInvocationStarted` and `AgentInvocationFinished` of one invocation.
fn assert_runs_inside(
    outer: &(String, OplogIndex, Option<OplogIndex>),
    inner: &(String, OplogIndex, Option<OplogIndex>),
) {
    let (outer_started, outer_finished) = (outer.1, outer.2.expect("the outer one finished"));
    let (inner_started, inner_finished) = (inner.1, inner.2.expect("the inner one finished"));
    assert!(
        outer_started < inner_started
            && inner_started < inner_finished
            && inner_finished < outer_finished,
        "{} starts and finishes inside {}: {outer_started}..{outer_finished} and \
         {inner_started}..{inner_finished}",
        inner.0,
        outer.0
    );
}

/// A method with a stream input waits for its next item while a sibling starts, runs and
/// returns. The input then ends and the stream method returns the sum. A real restart replays
/// both, in the order they added.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_stream_input_invocation_waits_while_a_sibling_runs_and_returns(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let tally_name = context.redis_prefix();
    let tally = agent_key!("SharedTally", tally_name.clone());
    let tally_id = executor.start_agent(&component.id, tally.clone()).await?;
    let caller = agent_key!("SharedTallyStreamCaller", tally_name.clone());
    let input_release: PromiseId = executor
        .invoke_and_await_typed(&component, &caller, "create_release", data_value!())
        .await?;

    let streaming = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let caller = caller.clone();
        let input_release = input_release.clone();
        let tally_name = tally_name.clone();
        async move {
            executor
                .invoke_and_await_typed::<u64>(
                    &component,
                    &caller,
                    "add_stream",
                    data_value!(tally_name, 1u64, input_release, vec![2u64, 3u64]),
                )
                .await
        }
    });
    wait_for_started(&executor, &tally_id, "add_stream", 1).await?;

    // The sibling must not wait for the stream method: its input ends only after the sibling
    // returned.
    let total: u64 = within(
        SETTLE_TIMEOUT,
        "the sibling, which must not wait for the stream method",
        executor.invoke_and_await_typed(
            &component,
            &tally,
            "add_when_released",
            data_value!(Option::<PromiseId>::None, 10u64),
        ),
    )
    .await??;
    assert_eq!(total, 10);
    assert!(!streaming.is_finished(), "the stream method did not wait");

    executor
        .complete_promise(&component.environment_id, &input_release, vec![1])
        .await?;
    assert_eq!(streaming.await??, 16);

    let streams = method_invocations(&executor, &tally_id, "add_stream").await?;
    let siblings = method_invocations(&executor, &tally_id, "add_when_released").await?;
    assert_eq!((streams.len(), siblings.len()), (1, 1));
    assert_runs_inside(&streams[0], &siblings[0]);

    let executor = executor.restart(Teardown::Drop).await?;
    let additions: Vec<u64> = executor
        .invoke_and_await_typed(&component, &tally, "additions", data_value!())
        .await?;
    assert_eq!(additions, vec![10, 6]);

    drop(executor);
    Ok(())
}

#[test]
#[timeout("3m")]
async fn settling_a_stopped_sibling_disposes_a_waiting_stream_without_eof(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for interrupt in [true, false] {
        let context = TestContext::new(last_unique_id);
        let executor = start(deps, &context).await?;
        let component = executor
            .component_dep(&context.default_environment_id, fixture)
            .store()
            .await?;
        let name = context.redis_prefix();
        let tally = agent_key!("SharedTally", name.clone());
        let id = executor.start_agent(&component.id, tally.clone()).await?;
        let caller = agent_key!("SharedTallyStreamCaller", name.clone());
        let release: PromiseId = executor
            .invoke_and_await_typed(&component, &caller, "create_release", data_value!())
            .await?;
        let streaming = tokio::spawn({
            let executor = executor.clone();
            let component = component.clone();
            let release = release.clone();
            async move {
                executor
                    .invoke_and_await_typed::<u64>(
                        &component,
                        &caller,
                        "add_stream",
                        data_value!(name, 3u64, release, vec![5u64, 7u64]),
                    )
                    .await
            }
        });
        wait_for_started(&executor, &id, "add_stream", 1).await?;
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let entries = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
                if entries.iter().any(|entry| matches!(&entry.entry,
                    PublicOplogEntry::StreamSession(params)
                        if matches!(StreamSessionRecord::from_value(params.record.value()), Ok(StreamSessionRecord::ConsumerItemValue(_)))
                )) {
                    return anyhow::Ok(());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await??;
        let mut returned = executor
            .gate_next_invocation_finished_append(&id.agent_id)
            .await;
        let completed = tokio::spawn({
            let executor = executor.clone();
            let component = component.clone();
            let tally = tally.clone();
            async move {
                executor
                    .invoke_and_await_typed::<u64>(
                        &component,
                        &tally,
                        "add_when_released",
                        data_value!(Option::<PromiseId>::None, 11u64),
                    )
                    .await
            }
        });
        returned.entered().await;
        let worker = executor.active_agent(&id).await.unwrap().primary();
        let kind = if interrupt {
            InterruptKind::Interrupt(Timestamp::now_utc().rounded())
        } else {
            InterruptKind::Suspend(Timestamp::now_utc().rounded())
        };
        let mut stopped = worker.set_interrupting(kind).await?.unwrap();
        worker.join_accepted_stops_for_test().await?;
        returned.release();
        assert_eq!(completed.await??, 11);
        tokio::time::timeout(Duration::from_secs(30), stopped.recv()).await??;
        worker.wait_for_stopped_cleanup_for_test().await?;
        let before = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
        let completed = before
            .iter()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
                    PublicAgentInvocation::AgentMethodInvocation(call)
                        if call.method_name == "add_when_released" =>
                    {
                        Some(call.invocation_id)
                    }
                    _ => None,
                },
                _ => None,
            })
            .expect("the completed sibling started");
        assert_eq!(before.iter().filter(|entry| matches!(&entry.entry,
            PublicOplogEntry::AgentInvocationSettled(params) if params.invocation_id == completed
        )).count(), 1);
        let waiting = before
            .iter()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
                    PublicAgentInvocation::AgentMethodInvocation(call)
                        if call.method_name == "add_stream" =>
                    {
                        Some(call.invocation_id)
                    }
                    _ => None,
                },
                _ => None,
            })
            .expect("the waiting stream invocation started");
        let finished = before
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::StreamSession(params) => {
                    match StreamSessionRecord::from_value(params.record.value()).unwrap() {
                        StreamSessionRecord::Finished(record)
                            if record.session_key
                                == StreamRegistrationInvocation::Local(waiting) =>
                        {
                            Some(record.result)
                        }
                        _ => None,
                    }
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            finished,
            if interrupt {
                vec![Err(SessionFailure::Interrupted(kind))]
            } else {
                vec![]
            }
        );
        assert!(
            !before
                .iter()
                .any(|entry| matches!(&entry.entry, PublicOplogEntry::Error(_)))
        );
        if interrupt {
            tokio::time::timeout(Duration::from_secs(30), streaming)
                .await??
                .expect_err("the waiting stream was interrupted without EOF");
        } else {
            assert!(!streaming.is_finished());
            executor.resume(&id, false).await?;
            executor
                .complete_promise(&component.environment_id, &release, vec![1])
                .await?;
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(30), streaming).await???,
                26
            );
            let additions: Vec<u64> = executor
                .invoke_and_await_typed(&component, &tally, "additions", data_value!())
                .await?;
            assert_eq!(
                additions,
                vec![11, 15],
                "reconstruction must not repeat either mutation"
            );
            let after = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
            assert_eq!(after.iter().filter(|entry| matches!(&entry.entry,
                PublicOplogEntry::AgentInvocationSettled(params) if params.invocation_id == completed
            )).count(), 1, "recovery must not settle the completed sibling twice");
        }
    }
    Ok(())
}

/// Two methods with a stream result overlap after their exports returned: A's producer waits on
/// a promise, so A stays in flight while B starts, streams all its items and finishes. A then
/// streams its items and finishes after B. A real restart replays both terminals where they lie.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn two_stream_result_invocations_overlap_and_finish_in_either_order(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let tally_name = context.redis_prefix();
    let tally = agent_key!("SharedTally", tally_name.clone());
    let tally_id = executor.start_agent(&component.id, tally.clone()).await?;
    let release: PromiseId = executor
        .invoke_and_await_typed(&component, &tally, "create_release", data_value!())
        .await?;
    let caller_a = agent_key!("SharedTallyStreamCaller", format!("{tally_name}-a"));
    let caller_b = agent_key!("SharedTallyStreamCaller", format!("{tally_name}-b"));

    let first = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let release = release.clone();
        let tally_name = tally_name.clone();
        async move {
            executor
                .invoke_and_await_typed::<Vec<u64>>(
                    &component,
                    &caller_a,
                    "collect_count",
                    data_value!(tally_name, Some(release), 2u64),
                )
                .await
        }
    });
    wait_for_started(&executor, &tally_id, "count_to", 1).await?;

    let second: Vec<u64> = within(
        SETTLE_TIMEOUT,
        "the second stream method, which must not wait for the first",
        executor.invoke_and_await_typed(
            &component,
            &caller_b,
            "collect_count",
            data_value!(tally_name.clone(), Option::<PromiseId>::None, 3u64),
        ),
    )
    .await??;
    assert_eq!(second, vec![1, 2, 3]);
    assert!(!first.is_finished(), "the first stream method did not wait");

    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    assert_eq!(first.await??, vec![1, 2]);

    let invocations = method_invocations(&executor, &tally_id, "count_to").await?;
    assert_eq!(invocations.len(), 2);
    assert_runs_inside(&invocations[0], &invocations[1]);

    let executor = executor.restart(Teardown::Drop).await?;
    let additions: Vec<u64> = executor
        .invoke_and_await_typed(&component, &tally, "additions", data_value!())
        .await?;
    assert_eq!(additions, vec![3, 2]);

    drop(executor);
    Ok(())
}

/// A real restart while a method with a stream input waits for its next item: replay hands the
/// stream method over to the invocation loop, still waiting, so a sibling starts, runs and
/// returns. The input then ends and the stream method returns the sum it read before and after
/// the restart, once.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_recovered_stream_input_invocation_keeps_waiting_while_a_sibling_runs(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let tally_name = context.redis_prefix();
    let tally = agent_key!("SharedTally", tally_name.clone());
    let tally_id = executor.start_agent(&component.id, tally.clone()).await?;
    let caller = agent_key!("SharedTallyStreamCaller", tally_name.clone());
    let input_release: PromiseId = executor
        .invoke_and_await_typed(&component, &caller, "create_release", data_value!())
        .await?;
    let key = IdempotencyKey::fresh();
    let params = || {
        data_value!(
            tally_name.clone(),
            1u64,
            input_release.clone(),
            vec![2u64, 3u64]
        )
    };
    executor
        .invoke_agent_with_key(&component, &caller, &key, "add_stream", params())
        .await?;
    wait_for_started(&executor, &tally_id, "add_stream", 1).await?;

    let executor = executor.restart(Teardown::Drop).await?;

    let total: u64 = within(
        SETTLE_TIMEOUT,
        "the sibling, which must not wait for the recovered stream method",
        executor.invoke_and_await_typed(
            &component,
            &tally,
            "add_when_released",
            data_value!(Option::<PromiseId>::None, 10u64),
        ),
    )
    .await??;
    assert_eq!(total, 10);

    executor
        .complete_promise(&component.environment_id, &input_release, vec![1])
        .await?;
    let sum: u64 = executor
        .invoke_and_await_agent_with_key(&component, &caller, &key, "add_stream", params())
        .await?
        .into_typed()?;
    assert_eq!(sum, 16);

    let streams = method_invocations(&executor, &tally_id, "add_stream").await?;
    let siblings = method_invocations(&executor, &tally_id, "add_when_released").await?;
    assert_eq!((streams.len(), siblings.len()), (1, 1));
    assert_runs_inside(&streams[0], &siblings[0]);
    let additions: Vec<u64> = executor
        .invoke_and_await_typed(&component, &tally, "additions", data_value!())
        .await?;
    assert_eq!(additions, vec![10, 6]);

    drop(executor);
    Ok(())
}

/// Every invocation waits: one for its next item of an external stream input, one on a promise.
/// The agent suspends, and no timer wakes it. The next input item wakes it and the stream method
/// returns; the promise then wakes the other one.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_stream_input_wait_and_a_promise_wait_suspend_the_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.suspend.suspend_after = Duration::from_secs(1);
                config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let tally_name = context.redis_prefix();
    let tally = agent_key!("SharedTally", tally_name.clone());
    let tally_id = executor.start_agent(&component.id, tally.clone()).await?;
    let release: PromiseId = executor
        .invoke_and_await_typed(&component, &tally, "create_release", data_value!())
        .await?;

    let caller = crate::agent::keyed_agent_id(
        component.environment_id,
        &agent_key!("SharedTallyStreamCaller", tally_name.clone()),
    );
    let fingerprint = executor.get_worker_metadata(&tally_id).await?.fingerprint.0;
    let (frames, mut responses, accepted) = crate::rpc::open_raw_session(
        &executor,
        crate::rpc::origin_observer_start(
            &executor,
            &component,
            &tally_id,
            &caller,
            "SharedTallyStreamCaller",
            fingerprint,
            &IdempotencyKey::fresh(),
            "add_stream",
        ),
    )
    .await?;
    wait_for_started(&executor, &tally_id, "add_stream", 1).await?;
    let waiting = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let tally = tally.clone();
        let release = release.clone();
        async move {
            executor
                .invoke_and_await_typed::<u64>(
                    &component,
                    &tally,
                    "add_when_released",
                    data_value!(Some(release), 10u64),
                )
                .await
        }
    });
    wait_for_started(&executor, &tally_id, "add_when_released", 1).await?;
    executor
        .wait_for_status(&tally_id, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;
    let loads = executor.instance_load_count(&tally_id.agent_id);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        executor.instance_load_count(&tally_id.agent_id),
        loads,
        "the agent resumed before its input arrived"
    );

    let stream_id = accepted.stream_mappings[0]
        .handle
        .as_ref()
        .unwrap()
        .stream_id;
    let items = [1u64, 2, 3];
    for (sequence, item) in items.into_iter().enumerate() {
        frames
            .send(InvocationRequest {
                request: Some(invocation_request::Request::InputItem(InputStreamItem {
                    transport_stream_id: 1,
                    sequence: sequence as u64,
                    durable_stream_id: stream_id,
                    epoch: accepted.epoch,
                    payload: Some(input_stream_item::Payload::Value(
                        SchemaValue::U64(item)
                            .try_into()
                            .map_err(anyhow::Error::msg)?,
                    )),
                })),
            })
            .await?;
    }
    frames
        .send(InvocationRequest {
            request: Some(invocation_request::Request::StreamEnd(StreamEnd {
                transport_stream_id: 1,
                producer_sequence: items.len() as u64,
                direction: StreamDirection::Input as i32,
                authored_by: StreamTerminalAuthor::Guest as i32,
                outcome: Some(StreamTerminal::Finished.try_into().unwrap()),
                durable_stream_id: stream_id,
                epoch: accepted.epoch,
                ..Default::default()
            })),
        })
        .await?;
    let mut output = None;
    while let Some(response) = within(
        SETTLE_TIMEOUT,
        "the next session message",
        responses.message(),
    )
    .await??
    {
        match response.response {
            Some(invocation_response::Response::Result(result)) => {
                let Some(invocation_session_result::Result::MethodResult(value)) = result.result
                else {
                    anyhow::bail!("missing method result");
                };
                output = Some(SchemaValue::try_from(value).map_err(anyhow::Error::msg)?);
            }
            Some(invocation_response::Response::Finished(_)) => break,
            _ => {}
        }
    }
    assert_eq!(output, Some(SchemaValue::U64(6)));
    assert!(
        executor.instance_load_count(&tally_id.agent_id) > loads,
        "the input did not resume the agent"
    );
    assert!(!waiting.is_finished(), "the promise wait did not wait");

    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    assert_eq!(waiting.await??, 16);
    let additions: Vec<u64> = executor
        .invoke_and_await_typed(&component, &tally, "additions", data_value!())
        .await?;
    assert_eq!(additions, vec![6, 10]);

    drop(executor);
    Ok(())
}

/// A real restart while a method with a stream result produces its stream: its producer waits on
/// a promise. Replay hands the stream method over to the invocation loop, still in flight, so a
/// sibling starts, runs and returns. The promise then lets the producer write its items, and the
/// caller reads the whole stream once.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_recovered_stream_result_invocation_keeps_producing_while_a_sibling_runs(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let tally_name = context.redis_prefix();
    let tally = agent_key!("SharedTally", tally_name.clone());
    let tally_id = executor.start_agent(&component.id, tally.clone()).await?;
    let release: PromiseId = executor
        .invoke_and_await_typed(&component, &tally, "create_release", data_value!())
        .await?;
    let caller = agent_key!("SharedTallyStreamCaller", tally_name.clone());
    let key = IdempotencyKey::fresh();
    let params = || data_value!(tally_name.clone(), Some(release.clone()), 3u64);
    executor
        .invoke_agent_with_key(&component, &caller, &key, "collect_count", params())
        .await?;
    wait_for_started(&executor, &tally_id, "count_to", 1).await?;

    let executor = executor.restart(Teardown::Drop).await?;

    let total: u64 = within(
        SETTLE_TIMEOUT,
        "the sibling, which must not wait for the recovered stream method",
        executor.invoke_and_await_typed(
            &component,
            &tally,
            "add_when_released",
            data_value!(Option::<PromiseId>::None, 10u64),
        ),
    )
    .await??;
    assert_eq!(total, 10);

    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    let items: Vec<u64> = executor
        .invoke_and_await_agent_with_key(&component, &caller, &key, "collect_count", params())
        .await?
        .into_typed()?;
    assert_eq!(items, vec![1, 2, 3]);

    let streams = method_invocations(&executor, &tally_id, "count_to").await?;
    let siblings = method_invocations(&executor, &tally_id, "add_when_released").await?;
    assert_eq!((streams.len(), siblings.len()), (1, 1));
    assert_runs_inside(&streams[0], &siblings[0]);
    let additions: Vec<u64> = executor
        .invoke_and_await_typed(&component, &tally, "additions", data_value!())
        .await?;
    assert_eq!(additions, vec![10, 3]);

    drop(executor);
    Ok(())
}

// Callers of overlapping invocations (5.2 Rule 9; 1.2 Rules 8 and 18). Each invocation's code,
// also its background work after its result, calls out with its own invocation's caller. A task
// that waits on in-guest state belongs to the invocation that started it, also after that
// invocation settled, so it keeps that invocation's caller, never the caller of the invocation
// that runs when the task resumes.

/// The start of the text of an agent principal. The rest is the agent's fingerprint.
fn agent_text_prefix(agent_id: &golem_common::model::AgentId) -> String {
    format!(
        "agent (\"{}\",\"agent:{}/",
        callers::GOLEM_ISSUER,
        golem_common::model::caller::agent_subject_uuid(agent_id).hyphenated()
    )
}

/// The original and the immediate caller of `original=<text> immediate=<text>`, with or
/// without a ` tokens=<count>` tail.
fn caller_roles(summary: &str) -> (String, String) {
    let rest = summary
        .strip_prefix("original=")
        .unwrap_or_else(|| panic!("{summary} does not start with the original caller"));
    let (original, rest) = rest
        .split_once(" immediate=")
        .unwrap_or_else(|| panic!("{summary} does not name the immediate caller"));
    let immediate = rest.split(" tokens=").next().unwrap_or(rest);
    (original.to_string(), immediate.to_string())
}

/// The accounts that call the agent in a test, and the start of the agent's own text.
struct Cast {
    alice: AccountId,
    bob: AccountId,
    carol: AccountId,
    agent_prefix: String,
}

impl Cast {
    fn new(agent_id: &golem_common::model::AgentId) -> Self {
        Self {
            alice: AccountId::new(),
            bob: AccountId::new(),
            carol: AccountId::new(),
            agent_prefix: agent_text_prefix(agent_id),
        }
    }

    /// Who a principal text names: `Alice`, `Bob`, `Carol`, `the agent`, or the text itself.
    fn who(&self, principal: &str) -> String {
        if principal.contains(&self.alice.to_string()) {
            "Alice".to_string()
        } else if principal.contains(&self.bob.to_string()) {
            "Bob".to_string()
        } else if principal.contains(&self.carol.to_string()) {
            "Carol".to_string()
        } else if principal.starts_with(&self.agent_prefix) {
            "the agent".to_string()
        } else {
            principal.to_string()
        }
    }

    /// Who `summary` (`original=<text> immediate=<text>`) names in each role.
    fn roles(&self, summary: &str) -> (String, String) {
        let (original, immediate) = caller_roles(summary);
        (self.who(&original), self.who(&immediate))
    }
}

fn roles_of(original: &str, immediate: &str) -> (String, String) {
    (original.to_string(), immediate.to_string())
}

async fn invoke_as<T: FromSchema>(
    executor: &(impl TestDsl + Sync),
    component: &ComponentDto,
    agent: &ParsedAgentKey,
    account: AccountId,
    method: &str,
    params: TypedSchemaValue,
) -> anyhow::Result<T> {
    executor
        .invoke_and_await_agent_as_caller(
            component,
            agent,
            callers::account(account),
            method,
            params,
        )
        .await?
        .into_typed::<T>()
}

/// Creates the probe agent `InvocationContextProbe(<prefix>-<suffix>)`, whose `caller_summary`
/// reports the caller of each call, and returns its name and ID.
async fn start_probe(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    context: &TestContext,
    suffix: &str,
) -> anyhow::Result<(String, OwnedAgentId)> {
    let name = format!("{}-{suffix}", context.redis_prefix());
    let id = executor
        .start_agent(
            &component.id,
            agent_key!("InvocationContextProbe", name.clone()),
        )
        .await?;
    Ok((name, id))
}

/// Waits until `n` `caller_summary` calls of the probe `probe_id` finished.
async fn await_probe_calls(
    executor: &impl TestDsl,
    probe_id: &OwnedAgentId,
    n: usize,
) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let finished = method_invocations(executor, probe_id, "caller_summary")
            .await?
            .into_iter()
            .filter(|(_, _, finished)| finished.is_some())
            .count();
        if finished >= n {
            return Ok(());
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "the probe was not called {n} times"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Waits until the first invocation of `method` on `agent_id` settled: its result is recorded
/// and its background work drained.
pub(crate) async fn await_settled(
    executor: &impl TestDsl,
    agent_id: &OwnedAgentId,
    method: &str,
) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let oplog = executor.get_oplog(agent_id, OplogIndex::INITIAL).await?;
        let started = oplog.iter().find_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
                PublicAgentInvocation::AgentMethodInvocation(call)
                    if call.method_name == method =>
                {
                    Some(call.invocation_id)
                }
                _ => None,
            },
            _ => None,
        });
        let settled = started.is_some_and(|invocation_id| {
            oplog.iter().any(|entry| {
                matches!(
                    &entry.entry,
                    PublicOplogEntry::AgentInvocationSettled(params)
                        if params.invocation_id == invocation_id
                )
            })
        });
        if settled {
            return Ok(());
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "the invocation of {method} did not settle"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Reads the agent's probe reports until it has kept `n` of them.
async fn await_probe_reports(
    executor: &(impl TestDsl + Sync),
    component: &ComponentDto,
    agent: &ParsedAgentKey,
    n: usize,
) -> anyhow::Result<Vec<String>> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let reports: Vec<String> = executor
            .invoke_and_await_typed(component, agent, "probe_reports", data_value!())
            .await?;
        if reports.len() >= n {
            return Ok(reports);
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "the agent kept {} of {n} probe reports",
            reports.len()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Two overlapping invocations of a `serial = false` agent, with different callers, each call
/// another agent while both run. Each callee sees its own invocation's caller as the original
/// caller and the agent as the immediate caller: there is no agent-wide caller. A real restart
/// replays what both callees saw.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn overlapping_invocations_call_out_with_their_own_callers(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let cast = Cast::new(&agent_id.agent_id);
    let (probe_a, _) = start_probe(&executor, &component, &context, "probe-a").await?;
    let (probe_b, _) = start_probe(&executor, &component, &context, "probe-b").await?;
    let release: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;

    let (alice, bob) = (cast.alice, cast.bob);
    let call_as = |account: AccountId, probe: String| {
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        let release = release.clone();
        tokio::spawn(async move {
            invoke_as::<String>(
                &executor,
                &component,
                &agent,
                account,
                "probe_when_released",
                data_value!(Some(release), probe),
            )
            .await
        })
    };
    let first = call_as(alice, probe_a);
    let second = call_as(bob, probe_b);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while method_invocations(&executor, &agent_id, "probe_when_released")
        .await?
        .len()
        < 2
    {
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "the two invocations did not start"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    let first = first.await??;
    let second = second.await??;
    assert_eq!(
        cast.roles(&first),
        roles_of("Alice", "the agent"),
        "{first}"
    );
    assert_eq!(
        cast.roles(&second),
        roles_of("Bob", "the agent"),
        "{second}"
    );

    let invocations = method_invocations(&executor, &agent_id, "probe_when_released").await?;
    let first_finished = invocations
        .iter()
        .filter_map(|(_, _, finished)| *finished)
        .min()
        .expect("the invocations finished");
    assert!(
        invocations
            .iter()
            .all(|(_, started, _)| *started < first_finished),
        "both invocations started before either finished: {invocations:?}"
    );

    // Each invocation also kept the caller it read; a restart reads it again in replay.
    let live = await_probe_reports(&executor, &component, &agent, 4).await?;
    let mut reads = live
        .iter()
        .filter_map(|report| report.strip_prefix("read "))
        .map(|read| cast.roles(read))
        .collect::<Vec<_>>();
    reads.sort();
    assert_eq!(
        reads,
        vec![roles_of("Alice", "Alice"), roles_of("Bob", "Bob")],
        "{live:?}"
    );
    drop(executor);
    let executor = start(deps, &context).await?;
    let replayed: Vec<String> = executor
        .invoke_and_await_typed(&component, &agent, "probe_reports", data_value!())
        .await?;
    assert_eq!(replayed, live);

    drop(executor);
    Ok(())
}

/// An invocation returns its result and leaves background work, which waits for a promise and a
/// timer and then calls another agent, while an overlapping invocation with another caller runs.
/// The background work calls out with its own invocation's caller, and the overlapping
/// invocation with its own. A real restart replays what both callees saw.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn background_work_after_the_result_calls_out_with_its_invocations_caller(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let cast = Cast::new(&agent_id.agent_id);
    let (probe_a, probe_a_id) = start_probe(&executor, &component, &context, "probe-a").await?;
    let (probe_b, _) = start_probe(&executor, &component, &context, "probe-b").await?;
    let release_a: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;
    let release_b: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;

    let (alice, bob) = (cast.alice, cast.bob);
    let returned: String = invoke_as(
        &executor,
        &component,
        &agent,
        alice,
        "probe_in_background",
        data_value!(release_a.clone(), probe_a),
    )
    .await?;
    assert_eq!(returned, "returned");

    let sibling = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        let release_b = release_b.clone();
        async move {
            invoke_as::<String>(
                &executor,
                &component,
                &agent,
                bob,
                "probe_when_released",
                data_value!(Some(release_b), probe_b),
            )
            .await
        }
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while method_invocations(&executor, &agent_id, "probe_when_released")
        .await?
        .is_empty()
    {
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "the overlapping invocation did not start"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    executor
        .complete_promise(&component.environment_id, &release_a, vec![1])
        .await?;
    await_probe_calls(&executor, &probe_a_id, 1).await?;
    assert!(
        !sibling.is_finished(),
        "the overlapping invocation runs while the background work calls out"
    );
    // The probe's call finishes before the background work receives its result and records it,
    // so Bob is released only after both of Alice's reports are in.
    await_probe_reports(&executor, &component, &agent, 2).await?;
    executor
        .complete_promise(&component.environment_id, &release_b, vec![1])
        .await?;
    let second = sibling.await??;
    assert_eq!(
        cast.roles(&second),
        roles_of("Bob", "the agent"),
        "{second}"
    );

    // The background work's read and probe report come first, then the overlapping invocation's.
    let live = await_probe_reports(&executor, &component, &agent, 4).await?;
    assert_eq!(live.len(), 4, "{live:?}");
    let report = |index: usize, kind: &str| {
        live[index]
            .strip_prefix(kind)
            .unwrap_or_else(|| panic!("report {index} is not a {kind}one: {live:?}"))
    };
    assert_eq!(
        cast.roles(report(0, "read ")),
        roles_of("Alice", "Alice"),
        "{live:?}"
    );
    assert_eq!(
        cast.roles(report(1, "probe ")),
        roles_of("Alice", "the agent"),
        "{live:?}"
    );
    assert_eq!(
        cast.roles(report(2, "read ")),
        roles_of("Bob", "Bob"),
        "{live:?}"
    );
    assert_eq!(live[3], format!("probe {second}"));

    drop(executor);
    let executor = start(deps, &context).await?;
    let replayed: Vec<String> = executor
        .invoke_and_await_typed(&component, &agent, "probe_reports", data_value!())
        .await?;
    assert_eq!(replayed, live);

    drop(executor);
    Ok(())
}

/// Alice's settled invocation left a task that calls a probe agent once woken, and Bob's invocation
/// wakes it and stays open until `release` completes.
struct LateProbeCall {
    executor: TestWorkerExecutor,
    component: ComponentDto,
    agent: ParsedAgentKey,
    agent_id: OwnedAgentId,
    probe_id: OwnedAgentId,
    release: PromiseId,
    bobs_key: IdempotencyKey,
}

impl LateProbeCall {
    /// Alice's invocation settled, and nothing woke its task yet.
    async fn start(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        fixture: &PrecompiledComponent,
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let executor = start(deps, &context).await?;
        let component = executor
            .component_dep(&context.default_environment_id, fixture)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
        let (probe, probe_id) = start_probe(&executor, &component, &context, "probe").await?;
        let release = executor
            .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
            .await?;
        let left: String = executor
            .invoke_and_await_typed(
                &component,
                &agent,
                "leave_probe_waiter",
                data_value!(0u64, probe),
            )
            .await?;
        assert_eq!(left, "returned");
        await_settled(&executor, &agent_id, "leave_probe_waiter").await?;
        Ok(Self {
            executor,
            component,
            agent,
            agent_id,
            probe_id,
            release,
            bobs_key: IdempotencyKey::fresh(),
        })
    }

    /// Starts Bob's invocation, or attaches to it when it already started.
    fn wake(&self) -> tokio::task::JoinHandle<anyhow::Result<AgentResult>> {
        self.executor.spawn_invoke_and_await_with_key(
            &self.component,
            &self.agent,
            &self.bobs_key,
            "wake_waiters_and_wait",
            data_value!(self.release.clone()),
        )
    }

    async fn complete_release(&self) -> anyhow::Result<()> {
        self.executor
            .complete_promise(&self.component.environment_id, &self.release, vec![1])
            .await?;
        Ok(())
    }

    /// The task made one call, and the probe ran it once, under the key that derives from Alice's
    /// invocation and the call's `Start`.
    async fn assert_one_call_of_alices_invocation(&self) -> anyhow::Result<()> {
        let oplog = self
            .executor
            .get_oplog(&self.agent_id, OplogIndex::INITIAL)
            .await?;
        let (_, alice) = started(&oplog, "leave_probe_waiter");
        let calls = oplog.starts_of("golem::rpc::wasm-rpc::invoke_and_await");
        assert_eq!(calls.len(), 1, "the task calls the probe once");
        let key =
            IdempotencyKey::derived(&IdempotencyKey::from_uuid(alice.0), calls[0].oplog_index);
        let expected = self
            .executor
            .finalized_invocation_key(
                &self.probe_id.agent_id,
                &InvocationRequestKey::Internal(key),
                "caller_summary",
            )
            .await?;
        let probed = method_invocations(&self.executor, &self.probe_id, "caller_summary")
            .await?
            .into_iter()
            .map(|(invocation_id, _, _)| invocation_id)
            .collect::<Vec<_>>();
        assert_eq!(
            probed,
            vec![format!("{}.{expected}", self.probe_id.agent_id)]
        );
        let call_tree = self
            .executor
            .stored_oplog(&self.probe_id.agent_id)
            .await
            .into_iter()
            .find_map(|entry| match entry {
                OplogEntry::AgentInvocationStarted {
                    invocation_id,
                    ancestors,
                    ..
                } if invocation_id == expected => Some(*ancestors),
                _ => None,
            })
            .expect("the probe started the call");
        assert_eq!(
            call_tree
                .on(&self.agent_id.agent_id)
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            vec![AncestorInvocation::Invocation(alice)],
            "the call descends from Alice's invocation alone"
        );
        Ok(())
    }
}

/// A fixed set of resource limits for every account.
struct FixedLimits(Arc<AtomicResourceEntry>);

#[async_trait]
impl ResourceLimits for FixedLimits {
    async fn initialize_account(
        &self,
        _account_id: AccountId,
    ) -> Result<Arc<AtomicResourceEntry>, WorkerExecutorError> {
        Ok(self.0.clone())
    }
}

/// A peer that keeps the body of each `POST` it gets, and whether it carried a `traceparent`.
struct TracedPosts {
    server: LocalHttpServer,
    received: Arc<std::sync::Mutex<Vec<(String, bool)>>>,
}

impl TracedPosts {
    async fn start() -> anyhow::Result<Self> {
        let received = Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept = received.clone();
        let server = LocalHttpServer::serve(axum::Router::new().route(
            "/",
            axum::routing::post(
                move |headers: axum::http::HeaderMap, body: String| async move {
                    kept.lock()
                        .unwrap()
                        .push((body, headers.contains_key("traceparent")));
                },
            ),
        ))
        .await?;
        Ok(Self { server, received })
    }

    fn url(&self) -> String {
        self.server.url("/")
    }

    fn received(&self) -> Vec<(String, bool)> {
        self.received.lock().unwrap().clone()
    }
}

/// Alice's invocation leaves work that does `action` when woken, and settles. Bob's invocation
/// wakes it, waits for it and then sends a request to `peer`. A real restart sends nothing again.
async fn post_beside_woken_work(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    action: &str,
    peer: &TracedPosts,
    overrides: TestExecutorOverrides,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let left: String = executor
        .invoke_and_await_typed(
            &component,
            &agent,
            "leave_worker",
            data_value!(action, peer.url()),
        )
        .await?;
    assert_eq!(left, "returned");
    await_settled(&executor, &agent_id, "leave_worker").await?;
    let woken: u64 = executor
        .invoke_and_await_typed(
            &component,
            &agent,
            "wake_then_post",
            data_value!(peer.url()),
        )
        .await?;
    assert_eq!(woken, 1);
    let live = peer.received();

    let executor = executor.restart(Teardown::Drop).await?;
    let total: u64 = executor
        .invoke_and_await_typed(&component, &agent, "total", data_value!())
        .await?;
    assert_eq!(total, 1, "the woken work completed once");
    assert_eq!(peer.received(), live, "replay sends no request again");
    Ok(())
}

/// Each invocation may send one request. The request of Alice's woken work counts against
/// Alice's invocation, so Bob's invocation, which waited for it, can still send its own.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_request_of_a_settled_invocations_task_does_not_use_the_wakers_call_limit(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let peer = TracedPosts::start().await?;
    let one_http_call = AtomicResourceEntry::new_with_all_limits(
        u64::MAX,
        usize::MAX,
        usize::MAX,
        u64::MAX,
        1,
        u64::MAX,
        u64::MAX,
        u64::MAX,
        AtomicResourceEntry::UNLIMITED_CONCURRENT_AGENTS,
        AtomicResourceEntry::UNLIMITED_OPLOG_WRITES_PER_SECOND,
    );
    let overrides = TestExecutorOverrides {
        resource_limits: Some(Arc::new(FixedLimits(Arc::new(one_http_call)))),
        ..Default::default()
    };
    post_beside_woken_work(
        last_unique_id,
        deps,
        agent_sdk_rust,
        "http",
        &peer,
        overrides,
    )
    .await?;
    assert_eq!(
        peer.received(),
        vec![("woken".to_string(), true), ("waker".to_string(), true)]
    );
    Ok(())
}

/// Alice's woken work turns the trace context headers off for its own requests. Bob's invocation
/// runs at that moment, and its request still carries them.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_task_that_turns_trace_headers_off_leaves_them_on_for_the_running_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let peer = TracedPosts::start().await?;
    post_beside_woken_work(
        last_unique_id,
        deps,
        agent_sdk_rust,
        "http-untraced",
        &peer,
        TestExecutorOverrides::default(),
    )
    .await?;
    assert_eq!(
        peer.received(),
        vec![("woken".to_string(), false), ("waker".to_string(), true)]
    );
    Ok(())
}

/// Alice's woken work reads its invocation ID while Bob's invocation runs. The host answers with
/// Alice's invocation. A real restart replays the same.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_task_of_a_settled_invocation_reads_the_id_of_that_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let peer = TracedPosts::start().await?;
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let _: String = executor
        .invoke_and_await_typed(
            &component,
            &agent,
            "leave_worker",
            data_value!("identify", ""),
        )
        .await?;
    await_settled(&executor, &agent_id, "leave_worker").await?;
    let _: u64 = executor
        .invoke_and_await_typed(
            &component,
            &agent,
            "wake_then_post",
            data_value!(peer.url()),
        )
        .await?;
    let live = await_probe_reports(&executor, &component, &agent, 1).await?;
    let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
    let (_, alice) = started(&oplog, "leave_worker");
    let observed = live[0].split(' ').next().unwrap();
    assert_eq!(
        observed,
        format!("{}.{}", agent_id.agent_id.0, alice.0),
        "{live:?}"
    );

    let executor = executor.restart(Teardown::Drop).await?;
    let replayed: Vec<String> = executor
        .invoke_and_await_typed(&component, &agent, "probe_reports", data_value!())
        .await?;
    assert_eq!(replayed, live);
    Ok(())
}

/// A task of Alice's settled invocation calls another agent while Bob's invocation, which woke it,
/// runs. The call's key derives from Alice's invocation, which the task belongs to (1.2 Rules 8
/// and 18). A real restart replays the completed call and the other agent runs nothing again.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_call_of_a_settled_invocations_task_has_a_key_of_that_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut late = LateProbeCall::start(last_unique_id, deps, agent_sdk_rust).await?;
    let waker = late.wake();
    await_probe_calls(&late.executor, &late.probe_id, 1).await?;
    assert!(
        !waker.is_finished(),
        "Bob's invocation runs during the call"
    );
    late.assert_one_call_of_alices_invocation().await?;
    late.complete_release().await?;
    assert_eq!(waker.await??.into_typed::<u64>()?, 1);
    let live = await_probe_reports(&late.executor, &late.component, &late.agent, 2).await?;

    late.executor = late.executor.restart(Teardown::Drop).await?;
    let replayed: Vec<String> = late
        .executor
        .invoke_and_await_typed(&late.component, &late.agent, "probe_reports", data_value!())
        .await?;
    assert_eq!(replayed, live);
    late.assert_one_call_of_alices_invocation().await?;
    Ok(())
}

/// The executor stops after the `Start` of such a call is committed and before the call is sent.
/// The recovered agent repairs the call at its own `Start`, and derives the same key.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_repaired_call_of_a_settled_invocations_task_keeps_the_key_of_that_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut late = LateProbeCall::start(last_unique_id, deps, agent_sdk_rust).await?;
    let mut gate = late
        .executor
        .gate_next_rpc_commit(&late.agent_id.agent_id, RpcCheckpoint::Start)
        .await;
    let waker = late.wake();
    within(
        GATE_TIMEOUT,
        "the committed Start of the call",
        gate.committed(),
    )
    .await?;
    assert!(
        method_invocations(&late.executor, &late.probe_id, "caller_summary")
            .await?
            .is_empty(),
        "the call is not sent before the crash"
    );
    gate.abort_return();
    waker.abort();
    let _ = waker.await;
    drop(gate);

    late.executor = late.executor.restart(Teardown::Drop).await?;
    let waker = late.wake();
    await_probe_calls(&late.executor, &late.probe_id, 1).await?;
    late.complete_release().await?;
    assert_eq!(waker.await??.into_typed::<u64>()?, 1);
    late.assert_one_call_of_alices_invocation().await?;
    Ok(())
}

/// A task of Alice's invocation waits on in-guest state, so the invocation settles without it.
/// Bob's invocation wakes the task and keeps running. The task still belongs to Alice's
/// invocation (1.2 Rule 8): it reads Alice as its caller, and calls another agent with Alice as
/// the original caller, never with Bob's caller. A real restart replays the same.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_task_resumed_after_its_invocation_settled_keeps_its_caller_beside_a_running_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let cast = Cast::new(&agent_id.agent_id);
    let (probe, probe_id) = start_probe(&executor, &component, &context, "probe").await?;
    let release: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;

    let (alice, bob) = (cast.alice, cast.bob);
    let left: String = invoke_as(
        &executor,
        &component,
        &agent,
        alice,
        "leave_probe_waiter",
        data_value!(0u64, probe),
    )
    .await?;
    assert_eq!(left, "returned");
    await_settled(&executor, &agent_id, "leave_probe_waiter").await?;

    let waker = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        let release = release.clone();
        async move {
            invoke_as::<u64>(
                &executor,
                &component,
                &agent,
                bob,
                "wake_waiters_and_wait",
                data_value!(release),
            )
            .await
        }
    });
    await_probe_calls(&executor, &probe_id, 1).await?;
    assert!(
        !waker.is_finished(),
        "the waking invocation runs while the task calls out"
    );
    let live = await_probe_reports(&executor, &component, &agent, 2).await?;
    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    assert_eq!(waker.await??, 1);

    assert_eq!(live.len(), 2, "{live:?}");
    let read = live[0]
        .strip_prefix("read ")
        .unwrap_or_else(|| panic!("the task's read comes first: {live:?}"));
    let probed = live[1]
        .strip_prefix("probe ")
        .unwrap_or_else(|| panic!("the probe report comes second: {live:?}"));
    assert_eq!(
        cast.roles(read),
        roles_of("Alice", "Alice"),
        "the task reads the caller of the invocation that started it: {read}"
    );
    assert_eq!(
        cast.roles(probed),
        roles_of("Alice", "the agent"),
        "the task calls out with the caller of the invocation that started it: {probed}"
    );

    drop(executor);
    let executor = start(deps, &context).await?;
    let replayed: Vec<String> = executor
        .invoke_and_await_typed(&component, &agent, "probe_reports", data_value!())
        .await?;
    assert_eq!(replayed, live);

    drop(executor);
    Ok(())
}

/// The same task, woken by Bob's invocation that returns at once, first waits on a timer, so it
/// reads its caller and calls out after the waking call returned. It keeps Alice's caller. A real
/// restart replays the same.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_task_resumed_after_its_invocation_settled_keeps_its_caller_after_the_waker_returned(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let cast = Cast::new(&agent_id.agent_id);
    let (probe, probe_id) = start_probe(&executor, &component, &context, "probe").await?;

    let (alice, bob) = (cast.alice, cast.bob);
    let left: String = invoke_as(
        &executor,
        &component,
        &agent,
        alice,
        "leave_probe_waiter",
        data_value!(300u64, probe),
    )
    .await?;
    assert_eq!(left, "returned");
    await_settled(&executor, &agent_id, "leave_probe_waiter").await?;
    let woken: u64 = invoke_as(
        &executor,
        &component,
        &agent,
        bob,
        "wake_waiters",
        data_value!(),
    )
    .await?;
    assert_eq!(woken, 1);

    await_probe_calls(&executor, &probe_id, 1).await?;
    let live = await_probe_reports(&executor, &component, &agent, 2).await?;
    assert_eq!(live.len(), 2, "{live:?}");
    let read = live[0]
        .strip_prefix("read ")
        .unwrap_or_else(|| panic!("the task's read comes first: {live:?}"));
    let probed = live[1]
        .strip_prefix("probe ")
        .unwrap_or_else(|| panic!("the probe report comes second: {live:?}"));
    assert_eq!(
        cast.roles(read),
        roles_of("Alice", "Alice"),
        "the task reads the caller of the invocation that started it: {read}"
    );
    assert_eq!(
        cast.roles(probed),
        roles_of("Alice", "the agent"),
        "the task calls out with the caller of the invocation that started it: {probed}"
    );

    drop(executor);
    let executor = start(deps, &context).await?;
    let replayed: Vec<String> = executor
        .invoke_and_await_typed(&component, &agent, "probe_reports", data_value!())
        .await?;
    assert_eq!(replayed, live);

    drop(executor);
    Ok(())
}

/// A settled task must not inspect the scope card of the invocation that wakes it.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_parked_rust_task_cannot_use_the_waking_invocations_scope_card(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .grant(
            "SharedTally",
            [parse_polymorphic_permission("card(*) @ * : inspect : *")?],
        )
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let cast = Cast::new(&agent_id.agent_id);
    let scope = || ScopeCard {
        scope_card_id: CardId::new(),
        root_card_ids: vec![CardId::new()],
        lower_positive: Vec::new(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        expires_at: None,
    };
    let alice_scope = scope();
    let bob_scope = scope();
    assert_ne!(alice_scope.scope_card_id, bob_scope.scope_card_id);

    let before: u64 = executor
        .invoke_and_await_agent_with_scope_card(
            &component,
            &agent,
            callers::account(cast.alice),
            &alice_scope,
            "leave_scope_waiter",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(before, 1, "Alice can inspect her scope before her result");
    await_settled(&executor, &agent_id, "leave_scope_waiter").await?;
    executor
        .wait_for_status(&agent_id, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    OplogShape::of(&executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?).assert_settled();

    // Bob remains in this method until Alice's task finishes its wallet and inspect calls.
    let woken: u64 = executor
        .invoke_and_await_agent_with_scope_card(
            &component,
            &agent,
            callers::account(cast.bob),
            &bob_scope,
            "wake_until_woken_line",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(woken, 1);
    let reports: Vec<String> = executor
        .invoke_and_await_typed(&component, &agent, "probe_reports", data_value!())
        .await?;
    assert_eq!(
        reports,
        vec!["scope=0 original=0"],
        "Alice's settled task has no usable lent scope, including Bob's"
    );

    drop(executor);
    Ok(())
}

/// Bob's call settles while a task that it woke keeps the agent busy, so the executor ends Bob's
/// call only when the next call runs. Carol's call starts in that moment, with a scope card. The
/// late end of Bob's call must not touch Carol's invocation: Carol's code reads Carol, its own
/// invocation ID, and its scope card. The woken task waits on a promise that the test completes
/// only after Carol's call returned.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn the_late_end_of_a_settled_invocation_keeps_the_caller_of_a_newer_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    // A wait on a promise can suspend the agent, and a suspension ends Bob's call on another
    // path. The first suspension check comes after the test's timeout.
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.suspend.wait_suspend_grace = Duration::from_secs(600);
            })),
            ..Default::default()
        },
    )
    .await?;
    // The wallet lists a lent scope card only to an agent that may inspect cards.
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .grant(
            "SharedTally",
            [parse_polymorphic_permission("card(*) @ * : inspect : *")?],
        )
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let cast = Cast::new(&agent_id.agent_id);
    let (probe, probe_id) = start_probe(&executor, &component, &context, "probe").await?;
    let release: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
        .await?;

    // Alice's call leaves a task that, once woken, keeps the agent busy until the test completes
    // `release`.
    let left: String = invoke_as(
        &executor,
        &component,
        &agent,
        cast.alice,
        "leave_probe_waiter_until_released",
        data_value!(release.clone(), probe),
    )
    .await?;
    assert_eq!(left, "returned");
    await_settled(&executor, &agent_id, "leave_probe_waiter_until_released").await?;
    // Bob's call wakes the task and settles.
    let woken: u64 = invoke_as(
        &executor,
        &component,
        &agent,
        cast.bob,
        "wake_waiters",
        data_value!(),
    )
    .await?;
    assert_eq!(woken, 1);
    await_settled(&executor, &agent_id, "wake_waiters").await?;
    // Carol's call starts while the woken task still waits on `release`.
    let scope_card = ScopeCard {
        scope_card_id: CardId::new(),
        root_card_ids: vec![CardId::new()],
        lower_positive: Vec::new(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        expires_at: None,
    };
    let observed: String = executor
        .invoke_and_await_agent_with_scope_card(
            &component,
            &agent,
            callers::account(cast.carol),
            &scope_card,
            "observe_scope",
            data_value!(),
        )
        .await?
        .into_typed()?;
    anyhow::ensure!(
        method_invocations(&executor, &probe_id, "caller_summary")
            .await?
            .is_empty(),
        "the woken task called out before the test completed its promise"
    );
    let (invocation_id, rest) = observed
        .split_once(' ')
        .expect("an invocation ID, a caller and a scope");
    let (caller, scope) = rest
        .rsplit_once(' ')
        .expect("an invocation ID, a caller and a scope");
    assert_eq!(
        cast.who(caller),
        "Carol",
        "Carol's call reads its own caller: {observed}"
    );
    let carols = method_invocations(&executor, &agent_id, "observe_scope").await?;
    assert_eq!(
        invocation_id,
        carols.first().expect("Carol's call started").0,
        "Carol's call reads its own invocation ID: {observed}"
    );
    assert_eq!(
        scope, "scope=yes",
        "Carol's call keeps its scope card: {observed}"
    );

    // Carol's checks are done, so the woken task may now read its caller and call the probe.
    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    await_probe_calls(&executor, &probe_id, 1).await?;
    drop(executor);
    Ok(())
}

/// A serial agent's method returns a stream at once, and the stream's producer calls another
/// agent after the method returned. The producer is background work of the method's invocation,
/// so the other agent sees the method's original caller, and the producing agent as the
/// immediate caller.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_stream_producer_calls_out_with_its_methods_caller(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let collector = agent_key!(
        "SharedTallyStreamCaller",
        format!("{}-collector", context.redis_prefix())
    );
    let producer_name = format!("{}-producer", context.redis_prefix());
    let producer = agent_key!("SharedTallyStreamCaller", producer_name.clone());
    executor
        .start_agent(&component.id, collector.clone())
        .await?;
    let producer_id = executor
        .start_agent(&component.id, producer.clone())
        .await?;
    let (probe, _) = start_probe(&executor, &component, &context, "probe").await?;

    let alice = AccountId::new();
    let items: Vec<String> = invoke_as(
        &executor,
        &component,
        &collector,
        alice,
        "collect_probe_stream",
        data_value!(producer_name, probe),
    )
    .await?;
    assert_eq!(items.len(), 1, "{items:?}");
    let (original, immediate) = caller_roles(&items[0]);
    assert!(
        original.contains(&alice.to_string()),
        "the producer calls out with the method's original caller: {}",
        items[0]
    );
    assert!(
        immediate.starts_with(&agent_text_prefix(&producer_id.agent_id)),
        "the producing agent is the immediate caller: {}",
        items[0]
    );

    drop(executor);
    Ok(())
}
