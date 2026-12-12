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
use crate::fork::start_with_local_resume_and_snapshot_policy;
use async_trait::async_trait;
use golem_api_grpc::proto::golem::worker::{
    InputStreamItem, InvocationRequest, StreamDirection, StreamEnd, StreamTerminalAuthor,
    input_stream_item, invocation_request, invocation_response, invocation_session_result,
};
use golem_common::model::AgentStatus;
use golem_common::model::account::AccountId;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::card::{CardId, ScopeCard, parse_polymorphic_permission};
use golem_common::model::component::ComponentDto;
use golem_common::model::durable_stream::StreamTerminal;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::{HostRequestBlobStoreWriteData, OplogEntry};
use golem_common::model::oplog::{
    OplogIndex, PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryWithIndex,
};
use golem_common::model::quota::{
    EnforcementAction, LeaseEpoch, ReserveResult, ResourceConcurrencyLimit, ResourceDefinitionId,
    ResourceLimit, ResourceName,
};
use golem_common::model::{IdempotencyKey, InvocationId, OwnedAgentId, PromiseId};
use golem_common::model::{Pod, RoutingTable, ShardEpoch, ShardId};
use golem_common::schema::{FromSchema, SchemaValue, TypedSchemaValue};
use golem_common::{agent_key, data_value};
use golem_service_base::clients::shard_manager::{
    BatchRenewalEntry, ExecutorEndpoint, QuotaError, ShardLease, ShardLeaseError, ShardManager,
    ShardManagerError, ShardRegistration,
};
use golem_service_base::model::quota_lease::{PendingReservation, QuotaLease};
use golem_service_base::storage::blob::{
    BlobMetadata, BlobStorageNamespace, ExistsResult, NormalizedBlobPath,
};
use golem_test_framework::dsl::SETTLE_TIMEOUT;
use golem_test_framework::dsl::TestDsl;
use golem_test_framework::dsl::{GATE_TIMEOUT, WorkerLogEventStream, poll_until, within};
use golem_test_framework::oplog::{Count, OplogRules, OplogShape, OplogView};
use golem_worker_executor::services::golem_config::{QuotaServiceConfig, SnapshotPolicy};
use golem_worker_executor::services::quota::{GrpcQuotaService, QuotaService};
use golem_worker_executor::services::quota::{LeaseInterest, QuotaAllocation, QuotaSettlement};
use golem_worker_executor_test_utils::Teardown;
use golem_worker_executor_test_utils::{
    BlobStorageDecorator, BlobStorageInner, WrappedBlobStorage,
};
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides, TestWorkerExecutor,
    WorkerExecutorTestDependencies, callers, start, start_with_overrides,
};
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::time::Duration;
use std::time::Instant;
use test_r::{inherit_test_dep, test, timeout};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Notify, Semaphore, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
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
#[timeout("180s")]
#[tracing::instrument]
async fn a_pending_blobstore_call_yields_to_a_sibling_and_replays_without_storage(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (operation, fail_first, missing) in [
        ("create_container", false, false),
        ("create_container", true, false),
        ("delete_container", false, false),
        ("delete_container", true, false),
        ("delete_container", false, true),
        ("copy_object", false, false),
        ("copy_object", true, false),
        ("move_object", false, false),
        ("move_object", true, false),
        ("clear", false, false),
        ("clear", true, false),
        ("delete_object", false, false),
        ("delete_object", true, false),
        ("delete_objects", false, false),
        ("delete_objects", true, false),
        ("write_data", false, false),
        ("write_data", true, false),
        ("container_exists", false, false),
        ("container_exists", true, false),
        ("get_container", false, false),
        ("get_container", true, false),
        ("has_object", false, false),
        ("has_object", true, false),
        ("has_object", false, true),
        ("object_info", false, false),
        ("object_info", true, false),
        ("object_info", false, true),
        ("get_data", false, false),
        ("get_data", true, false),
        ("get_data", false, true),
        ("list_objects", false, false),
        ("list_objects", true, false),
    ] {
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
        golem_common::model::oplog::host_functions::HostFunctionName::BlobstoreContainerDeleteObject,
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

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_cancelled_blobstore_mutation_retains_initiation_retries_and_completion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (operation, during_start, fail_first) in [
        ("create_container", true, false),
        ("create_container", false, false),
        ("create_container", false, true),
        ("delete_container", true, false),
        ("delete_container", false, false),
        ("delete_container", false, true),
        ("copy_object", true, false),
        ("copy_object", false, false),
        ("copy_object", false, true),
        ("move_object", true, false),
        ("move_object", false, false),
        ("move_object", false, true),
        ("clear", true, false),
        ("clear", false, false),
        ("clear", false, true),
        ("delete_object", true, false),
        ("delete_object", false, false),
        ("delete_object", false, true),
        ("delete_objects", true, false),
        ("delete_objects", false, false),
        ("delete_objects", false, true),
        ("write_data", true, false),
        ("write_data", false, false),
        ("write_data", false, true),
    ] {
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
                                golem_common::model::oplog::host_functions::HostFunctionName::BlobstoreBlobstoreCreateContainer
                                | golem_common::model::oplog::host_functions::HostFunctionName::BlobstoreBlobstoreDeleteContainer
                                | golem_common::model::oplog::host_functions::HostFunctionName::BlobstoreBlobstoreCopyObject
                                | golem_common::model::oplog::host_functions::HostFunctionName::BlobstoreBlobstoreMoveObject))
                            || matches!(entry, OplogEntry::Start { function_name:
                                golem_common::model::oplog::host_functions::HostFunctionName::BlobstoreContainerClear
                                | golem_common::model::oplog::host_functions::HostFunctionName::BlobstoreContainerDeleteObject
                                | golem_common::model::oplog::host_functions::HostFunctionName::BlobstoreContainerDeleteObjects
                                | golem_common::model::oplog::host_functions::HostFunctionName::BlobstoreContainerWriteData, .. })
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

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn an_incomplete_blobstore_call_repairs_its_original_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for operation in [
        "create_container",
        "delete_container",
        "copy_object",
        "move_object",
        "move_object_after_effect",
        "clear",
        "delete_object",
        "delete_objects",
        "write_data",
        "container_exists",
        "get_data",
        "list_objects",
    ] {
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
    }
    Ok(())
}

struct FixedQuotaPeer {
    initial: Mutex<Option<QuotaLease>>,
    demand: mpsc::UnboundedSender<BatchRenewalEntry>,
}

#[async_trait]
impl ShardManager for FixedQuotaPeer {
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
        reservation: golem_common::model::quota::Reservation,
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
        Duration::from_millis(10),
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
            executor.gate_next_oplog_function_end(&worker.agent_id,
                golem_common::model::oplog::host_functions::HostFunctionName::GolemQuotaReservationCommit, false)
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
        golem_common::model::oplog::host_functions::HostFunctionName::GolemQuotaReservationCommit,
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
                golem_common::model::oplog::host_functions::HostFunctionName::GolemQuotaTokenReserve,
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
        golem_common::model::oplog::host_functions::HostFunctionName::GolemQuotaTokenReserve,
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
        golem_common::model::oplog::host_functions::HostFunctionName::GolemQuotaTokenReserve,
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
        Duration::from_millis(10),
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
    let (release, args, method) = if go_guest {
        let index: i64 = executor
            .invoke_and_await_typed(&component, &agent, create, data_value!())
            .await?;
        (
            executor
                .promise_id(&worker, OplogIndex::from_u64(index as u64))
                .await?,
            data_value!(index, resource.0.clone()),
            "quota-overlap",
        )
    } else {
        let release: PromiseId = executor
            .invoke_and_await_typed(&component, &agent, create, data_value!())
            .await?;
        let args = data_value!(resource.0.clone(), release.clone());
        (release, args, "overlapQuota")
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
    let total: u64 = executor
        .invoke_and_await_typed(&component, &agent, "total", data_value!())
        .await?;
    assert_eq!(total, 1);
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
/// The live stdout of that moment names B; the recorded log names A. B's own line names B.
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

    drop(executor);
    Ok(())
}

/// A leaves background work that waits on in-guest state and settles. With `hold_open`, B
/// starts and waits on a promise. A short C wakes the work and ends; the work then waits on a
/// timer and writes a line after C ended, while B still runs or while no invocation runs. The
/// recorded line names its writer A (Rule 8) in both cases, not C, whose call ended, and not the
/// absence of an invocation.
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

/// The serial gate on a default agent: `Tally` keeps `serial = true`, so B starts only after A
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
async fn await_settled(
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
