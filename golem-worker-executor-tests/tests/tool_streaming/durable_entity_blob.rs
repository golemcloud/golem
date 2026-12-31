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

use super::support::{
    canonical_command_input, extracted_metadata, provider_tool, rust_provider_deployment,
};
use super::*;
use anyhow::{Context as _, ensure};
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::card::{
    InvocationWalletPin, PublicInvocationWalletPin, WalletVersionToken,
};
use golem_common::model::component::ComponentDto;
use golem_common::model::invocation_context::{AttributeValue, SpanId, TraceId};
use golem_common::model::oplog::payload::types::encode_span_data;
use golem_common::model::oplog::{
    AttributeMap, HostRequest, HostResponse, OplogPayload, PublicAttribute, PublicAttributeValue,
    PublicEntityCallMode, PublicEntityInvocationOperation, PublicSpanAttributes, PublicSpanData,
    PublicSpanKind, PublicSpanStarted, SpanAttributes, SpanData, SpanKind, SpanStarted,
    StringAttributeValue,
};
use golem_common::model::{AgentId, AgentInvocationPayload};
use golem_common::schema::tool::Tool;
use golem_service_base::storage::blob::{BlobStorage, BlobStorageNamespace};
use golem_test_framework::dsl::GATE_TIMEOUT;
use golem_test_framework::oplog::{Count, Key, OplogRules, OplogView};
use golem_worker_executor::services::HasOplog;
use golem_worker_executor::services::active_agents::ActiveAgent;
use golem_worker_executor::services::blob_store::{
    BlobStoreError, BlobStoreService, DefaultBlobStoreService,
};
use golem_worker_executor::services::oplog::{Oplog, OplogOps, resolve_finished_result};
use golem_worker_executor::services::resource_limits::{AtomicResourceEntry, ResourceLimits};
use golem_worker_executor::worker::entity_slot::EntitySlot;
use golem_worker_executor::worker::{EvictionClass, Worker};
use golem_worker_executor::workerctx::default::Context as DefaultContext;
use golem_worker_executor_test_utils::start_with_resource_limits_and_overrides;
use std::path::Path;
use test_r::test;

use crate::blob_mutation_storage::MutationStorage;

/// The result of `clock-race write-blob` with [`write_blob_input`].
const WRITE_BLOB_RESULT: &str = "blob:container/destination:1357";

struct SharedBlobLimits(Arc<AtomicResourceEntry>);

#[async_trait::async_trait]
impl ResourceLimits for SharedBlobLimits {
    async fn initialize_account(
        &self,
        _account_id: AccountId,
    ) -> Result<Arc<AtomicResourceEntry>, WorkerExecutorError> {
        Ok(self.0.clone())
    }
}

struct ReleaseMutation(Arc<MutationStorage>);

impl Drop for ReleaseMutation {
    fn drop(&mut self) {
        self.0.release.add_permits(1);
    }
}

#[test]
#[timeout("2m")]
async fn durable_entity_blob_write_completion_control(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    write_and_reconstruct(last_unique_id, deps, provider, false).await
}

#[test]
#[timeout("2m")]
async fn durable_entity_blob_write_survives_owner_fence_and_repairs_same_key(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    write_and_reconstruct(last_unique_id, deps, provider, true).await
}

async fn invoke_blob_tool(
    executor: &TestWorkerExecutor,
    owner: &OwnedAgentId,
    fingerprint: AgentFingerprint,
    key: &InvocationId,
    input: &TypedSchemaValue,
    caller: Caller,
) -> Result<AgentInvocationResult, WorkerExecutorError> {
    let active = executor
        .production_active_agent(owner)
        .await
        .ok_or_else(|| WorkerExecutorError::runtime("expected the existing durable owner"))?;
    active
        .primary()
        .invoke_external_tool(
            fingerprint,
            *key,
            ToolName::try_from("clock-race").unwrap(),
            vec!["write-blob".into()],
            input.clone(),
            InvocationContextStack::fresh(),
            caller,
            None,
            Default::default(),
            None,
        )
        .await
        .map(|output| output.result)
}

fn assert_output(result: AgentInvocationResult) -> anyhow::Result<()> {
    let AgentInvocationResult::ExternalTool { result: Ok(result) } = result else {
        anyhow::bail!("expected successful real tool result, got {result:?}");
    };
    ensure!(
        result.result.map(|value| value.into_parts().1)
            == Some(SchemaValue::String(WRITE_BLOB_RESULT.into()))
    );
    Ok(())
}

/// `clock-race write-blob` of `destination` in `container` with the contents `1357`.
fn write_blob_input(definition: &Tool) -> anyhow::Result<TypedSchemaValue> {
    canonical_command_input(
        definition,
        "write-blob",
        vec![
            ("container", SchemaValue::String("container".into())),
            ("object", SchemaValue::String("destination".into())),
            ("contents", SchemaValue::String("1357".into())),
        ],
    )
    .context("provider fixture must be rebuilt with clock-race/write-blob")
}

/// The executor, the seeded blob store and the `NapFetchOwner` agent that calls
/// `clock-race write-blob`.
struct BlobOwner {
    environment_id: EnvironmentId,
    service: Arc<DefaultBlobStoreService>,
    limits: Arc<AtomicResourceEntry>,
    resource_limits: Arc<SharedBlobLimits>,
    overrides: TestExecutorOverrides,
    executor: TestWorkerExecutor,
    component: ComponentDto,
    input: TypedSchemaValue,
    name: ParsedAgentKey,
    worker_id: OwnedAgentId,
    fingerprint: AgentFingerprint,
    owner: OwnedAgentId,
    active: Arc<ActiveAgent<DefaultContext>>,
    worker: Arc<Worker<DefaultContext>>,
    key: InvocationId,
    caller: Caller,
}

/// The original `write-blob` invocation, spawned so that the test can hold its write.
type BlobInvocation =
    tokio_util::task::AbortOnDropHandle<Result<AgentInvocationResult, WorkerExecutorError>>;

/// The write held in the blob storage, before its effect completes.
struct HeldWrite {
    before: OplogSnapshot,
    window: Window,
    /// The entity slot that runs the tool.
    slot: Arc<EntitySlot>,
}

async fn write_and_reconstruct(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    fence: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let storage = Arc::new(MutationStorage::default());
    let _release = ReleaseMutation(storage.clone());
    let mut fixture = start_blob_owner(deps, &context, provider, &storage, fence).await?;

    storage.armed.store(true, Ordering::SeqCst);
    let mut invocation = Some(tokio_util::task::AbortOnDropHandle::new(tokio::spawn({
        let executor = fixture.executor.clone();
        let owner = fixture.owner.clone();
        let input = fixture.input.clone();
        let caller = fixture.caller.clone();
        let fingerprint = fixture.fingerprint;
        let key = fixture.key;
        async move { invoke_blob_tool(&executor, &owner, fingerprint, &key, &input, caller).await }
    })));
    let held = hold_write_and_inspect(&fixture, &storage, &invocation).await?;
    let mut competing = Box::pin(fixture.service.write_data(
        fixture.limits.clone(),
        fixture.environment_id,
        "container",
        "competing",
        b"123",
    ));
    ensure!(futures::poll!(&mut competing).is_pending());

    let stopped = if fence {
        Some(fence_owner(&fixture, &storage, &held, &mut invocation, &mut competing).await?)
    } else {
        None
    };
    let settled = release_and_settle(
        &fixture,
        &storage,
        &held,
        stopped,
        &mut invocation,
        competing,
    )
    .await?;

    fixture
        .executor
        .shutdown_and_wait_for_invocation_loops()
        .await?;
    drop(fixture.executor);
    fixture.executor = start_with_resource_limits_and_overrides(
        deps,
        &context,
        fixture.resource_limits.clone(),
        fixture.overrides.clone(),
    )
    .await?;

    let reconstructed_owner =
        reconstruct_completed_owner(&fixture, &storage, &held, &settled).await?;
    evict_completed_owner(&fixture.executor, reconstructed_owner).await
}

/// Seeds the blob store, starts the executor over it and starts the owner agent.
async fn start_blob_owner(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    provider: &PrecompiledComponent,
    storage: &Arc<MutationStorage>,
    fence: bool,
) -> anyhow::Result<BlobOwner> {
    let environment_id = context.default_environment_id;
    let service = Arc::new(DefaultBlobStoreService::new(storage.clone()));
    let limits = Arc::new(AtomicResourceEntry::new_with_blob_storage_limit(10));
    service
        .create_container(environment_id, "container".into())
        .await
        .map_err(anyhow::Error::msg)?;
    for (object, bytes, delta) in [("source", &b"seed"[..], 4), ("destination", &b"z"[..], 1)] {
        let mutation = service
            .write_data(limits.clone(), environment_id, "container", object, bytes)
            .await
            .map_err(anyhow::Error::msg)?;
        ensure!(mutation.bytes_delta == delta);
    }
    let environment = Arc::new(TestEnvironmentStateService::default());
    let resource_limits = Arc::new(SharedBlobLimits(limits.clone()));
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(environment.clone()),
        wrap_blob_store_service: Some(Arc::new({
            let service = service.clone();
            move |_| service.clone()
        })),
        ..Default::default()
    };
    let executor = start_with_resource_limits_and_overrides(
        deps,
        context,
        resource_limits.clone(),
        overrides.clone(),
    )
    .await?;
    let component = executor
        .component_dep(&environment_id, provider)
        .store()
        .await?;
    let metadata = extracted_metadata(deps, &provider.wasm_name).await?;
    let definition = provider_tool(&metadata.tools, "clock-race")
        .context("provider must export real clock-race metadata")?;
    let input = write_blob_input(definition)?;
    environment.set_tool_deployment(
        environment_id,
        component.id,
        component.revision,
        Some(
            rust_provider_deployment(context.account_id, &component, metadata.tools)
                .bound_to("NapFetchOwner")
                .build(),
        ),
    );
    let name = agent_key!("NapFetchOwner", format!("entity-blob-{fence}"));
    let worker_id = executor.start_agent(&component.id, name.clone()).await?;
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    let owner = OwnedAgentId::new(environment_id, &worker_id.agent_id);
    let active = executor
        .production_active_agent(&owner)
        .await
        .context("existing durable owner")?;
    let worker = active.primary();
    Ok(BlobOwner {
        environment_id,
        service,
        limits,
        resource_limits,
        overrides,
        executor,
        component,
        input,
        name,
        worker_id,
        fingerprint,
        owner,
        active,
        worker,
        key: InvocationId(uuid::Uuid::new_v4()),
        caller: callers::account(context.account_id),
    })
}

/// The write reaches the blob storage and is held there: two effects are done, the quota and
/// the environment mutex are reserved, and the tool root and blob `Start` have no terminal.
async fn hold_write_and_inspect(
    fixture: &BlobOwner,
    storage: &MutationStorage,
    invocation: &Option<BlobInvocation>,
) -> anyhow::Result<HeldWrite> {
    let executor = &fixture.executor;
    let environment_id = fixture.environment_id;
    storage.pending.notified().await;
    ensure!(!invocation.as_ref().unwrap().is_finished());
    ensure!(storage.entered.load(Ordering::SeqCst) == 3);
    ensure!(storage.effects.load(Ordering::SeqCst) == 2);
    ensure!(storage.completed.load(Ordering::SeqCst) == 0);
    ensure!(storage.dropped.load(Ordering::SeqCst) == 0);
    ensure!(!fixture.limits.try_record_blob_storage_delta(3));
    ensure!(fixture.service.mutation_failure(environment_id).is_none());
    executor.commit_oplog(&fixture.worker_id.agent_id).await?;
    let before = capture_snapshot(
        executor,
        &fixture.worker_id.agent_id,
        fixture.worker.oplog(),
    )
    .await?;
    let window = read_window(&before.public, &fixture.key, &fixture.input, 0)?;
    assert_terminals(&before.public, window, false)?;
    let slot = fixture
        .active
        .entity_slots()
        .into_iter()
        .find(|slot| {
            slot.active_invocations()
                .iter()
                .any(|invocation| invocation.invocation_id.start_index() == window.root)
        })
        .context("actual component runner slot")?;
    let registered = slot.active_invocations();
    ensure!(registered.len() == 1 && registered[0].store_attached);
    ensure!(registered[0].linear_memory_bytes > 0);
    ensure!(
        fixture
            .active
            .execution()
            .lane()
            .metadata()
            .active_invocation_count
            == 2
    );
    Ok(HeldWrite {
        before,
        window,
        slot,
    })
}

/// Interrupts the owner while the write is held: the caller fails and the slot is released,
/// but the reserved provider, the quota, the environment mutex and the owner oplog stay as
/// they were. Returns the oplog after the stop.
async fn fence_owner<F, M>(
    fixture: &BlobOwner,
    storage: &MutationStorage,
    held: &HeldWrite,
    invocation: &mut Option<BlobInvocation>,
    competing: &mut F,
) -> anyhow::Result<OplogSnapshot>
where
    F: Future<Output = Result<M, BlobStoreError>> + Unpin,
{
    let executor = &fixture.executor;
    let worker = &fixture.worker;
    let environment_id = fixture.environment_id;
    let slot = &held.slot;
    executor.interrupt(&fixture.worker_id).await?;
    worker.join_accepted_stops_for_test().await?;
    worker.retained_cleanup_for_test().await?;
    ensure!(!worker.is_loaded().await);
    ensure!(invocation.take().unwrap().await?.is_err());
    ensure!(slot.active_invocation_count() == 0 && slot.charged_linear_memory_bytes() == 0);
    ensure!(!slot.is_accepting());
    ensure!(
        fixture
            .active
            .execution()
            .lane()
            .metadata()
            .active_invocation_count
            == 0
    );
    ensure!(
        storage.dropped.load(Ordering::SeqCst) == 0,
        "whole ComponentEntityRunner cancellation dropped the reserved provider"
    );
    ensure!(storage.completed.load(Ordering::SeqCst) == 0);
    ensure!(!fixture.limits.try_record_blob_storage_delta(3));
    ensure!(fixture.service.mutation_failure(environment_id).is_none());
    ensure!(
        futures::poll!(&mut *competing).is_pending(),
        "caller loss released the environment mutex"
    );
    let stopped = capture_snapshot(executor, &fixture.worker_id.agent_id, worker.oplog()).await?;
    assert_prefix(&held.before, &stopped)?;
    ensure!(read_window(&stopped.public, &fixture.key, &fixture.input, 0)? == held.window);
    assert_terminals(&stopped.public, held.window, false)?;
    assert_bytes(storage, environment_id, b"z").await?;
    Ok(stopped)
}

/// The completed owner oplog, and the number of puts the storage has seen.
struct Settled {
    completed: OplogSnapshot,
    expected_puts: usize,
    /// The owner that completed the write, kept until the end of the test.
    _completed_owner: Arc<ActiveAgent<DefaultContext>>,
}

/// Releases the held write: the competing write exceeds the quota, the write completes once,
/// and the original key returns the result. After a fence the owner resumes and repairs the
/// same key. Completed replay of the key does not repeat the put.
async fn release_and_settle<F, M>(
    fixture: &BlobOwner,
    storage: &MutationStorage,
    held: &HeldWrite,
    stopped: Option<OplogSnapshot>,
    invocation: &mut Option<BlobInvocation>,
    competing: F,
) -> anyhow::Result<Settled>
where
    F: Future<Output = Result<M, BlobStoreError>>,
{
    let executor = &fixture.executor;
    let environment_id = fixture.environment_id;
    let window = held.window;
    let fenced = stopped.is_some();
    storage.release.add_permits(1);
    ensure!(matches!(
        competing.await,
        Err(BlobStoreError::LimitExceeded(_))
    ));
    ensure!(storage.completed.load(Ordering::SeqCst) == 1);
    ensure!(storage.dropped.load(Ordering::SeqCst) == 0);
    ensure!(storage.entered.load(Ordering::SeqCst) == 3);
    ensure!(storage.effects.load(Ordering::SeqCst) == 3);
    assert_bytes(storage, environment_id, b"1357").await?;
    assert_exact_stock_eight(&fixture.service, fixture.limits.clone(), environment_id).await?;
    if let Some(stopped) = stopped {
        let settled = capture_snapshot(
            executor,
            &fixture.worker_id.agent_id,
            fixture.worker.oplog(),
        )
        .await?;
        assert_snapshots_equal(&stopped, &settled)
            .context("service settlement wrote or changed an owner-oplog record")?;
        assert_terminals(&settled.public, window, false)?;
        executor.resume(&fixture.worker_id, false).await?;
        assert_output(
            invoke_blob_tool(
                executor,
                &fixture.owner,
                fixture.fingerprint,
                &fixture.key,
                &fixture.input,
                fixture.caller.clone(),
            )
            .await?,
        )?;
    } else {
        assert_output(invocation.take().unwrap().await??)?;
        ensure!(held.slot.active_invocation_count() == 0);
    }

    let completed_owner = executor
        .production_active_agent(&fixture.owner)
        .await
        .context("completed durable owner")?;
    let completed = capture_snapshot(
        executor,
        &fixture.worker_id.agent_id,
        completed_owner.primary().oplog(),
    )
    .await?;
    assert_prefix(&held.before, &completed)?;
    ensure!(read_window(&completed.public, &fixture.key, &fixture.input, 1)? == window);
    assert_terminals(&completed.public, window, true)?;
    let expected_puts = if fenced { 5 } else { 4 };
    ensure!(storage.entered.load(Ordering::SeqCst) == expected_puts);
    ensure!(
        storage.effects.load(Ordering::SeqCst) == expected_puts,
        "incomplete repair may repeat the same-key put, completed replay may not"
    );
    ensure!(storage.completed.load(Ordering::SeqCst) == 1);
    ensure!(storage.dropped.load(Ordering::SeqCst) == 0);
    assert_exact_stock_eight(&fixture.service, fixture.limits.clone(), environment_id).await?;
    let expected_puts = expected_puts + 1;
    ensure!(storage.entered.load(Ordering::SeqCst) == expected_puts);
    ensure!(storage.effects.load(Ordering::SeqCst) == expected_puts);
    assert_bytes(storage, environment_id, b"1357").await?;
    assert_output(
        invoke_blob_tool(
            executor,
            &fixture.owner,
            fixture.fingerprint,
            &fixture.key,
            &fixture.input,
            fixture.caller.clone(),
        )
        .await?,
    )?;
    ensure!(storage.effects.load(Ordering::SeqCst) == expected_puts);
    Ok(Settled {
        completed,
        expected_puts,
        _completed_owner: completed_owner,
    })
}

/// After the restart the owner keeps its fingerprint, answers a follow-up and reconstructs the
/// completed write from its oplog without repeating the put. Returns the reconstructed owner.
async fn reconstruct_completed_owner(
    fixture: &BlobOwner,
    storage: &MutationStorage,
    held: &HeldWrite,
    settled: &Settled,
) -> anyhow::Result<Arc<ActiveAgent<DefaultContext>>> {
    let executor = &fixture.executor;
    let environment_id = fixture.environment_id;
    let expected_puts = settled.expected_puts;
    ensure!(
        executor
            .get_worker_metadata(&fixture.worker_id)
            .await?
            .fingerprint
            == fixture.fingerprint
    );
    let follow_up = executor
        .invoke_and_await_agent(
            &fixture.component,
            &fixture.name,
            "follow_up",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    ensure!(follow_up == "settled");
    let reconstructed_owner = executor
        .production_active_agent(&fixture.owner)
        .await
        .context("reconstructed durable owner")?;
    let reconstructed = capture_snapshot(
        executor,
        &fixture.worker_id.agent_id,
        reconstructed_owner.primary().oplog(),
    )
    .await?;
    assert_prefix(&settled.completed, &reconstructed)?;
    ensure!(read_window(&reconstructed.public, &fixture.key, &fixture.input, 1)? == held.window);
    assert_terminals(&reconstructed.public, held.window, true)?;
    ensure!(storage.entered.load(Ordering::SeqCst) == expected_puts);
    ensure!(storage.effects.load(Ordering::SeqCst) == expected_puts);
    ensure!(storage.dropped.load(Ordering::SeqCst) == 0);
    assert_exact_stock_eight(&fixture.service, fixture.limits.clone(), environment_id).await?;
    ensure!(storage.entered.load(Ordering::SeqCst) == expected_puts + 1);
    ensure!(storage.effects.load(Ordering::SeqCst) == expected_puts + 1);
    assert_bytes(storage, environment_id, b"1357").await?;
    Ok(reconstructed_owner)
}

/// The reconstructed owner becomes idle, is evicted and releases every slot and lane
/// invocation.
async fn evict_completed_owner(
    executor: &TestWorkerExecutor,
    reconstructed_owner: Arc<ActiveAgent<DefaultContext>>,
) -> anyhow::Result<()> {
    let primary = reconstructed_owner.primary();
    spin_until(
        GATE_TIMEOUT,
        "the completed owner to become idle for final eviction",
        || async {
            let class = primary.eviction_class().await;
            Ok(if class == Some(EvictionClass::LoadedIdle) {
                Ok(())
            } else {
                Err(format!("eviction class {class:?}"))
            })
        },
    )
    .await?;
    ensure!(primary.stop_if_evictable(EvictionClass::LoadedIdle).await);
    primary.await_ready_to_process_commands().await?;
    primary.retained_cleanup_for_test().await?;
    executor.shutdown_and_wait_for_invocation_loops().await?;
    ensure!(!reconstructed_owner.primary().is_loaded().await);
    ensure!(
        reconstructed_owner
            .entity_slots()
            .iter()
            .all(|slot| slot.active_invocation_count() == 0)
    );
    ensure!(
        reconstructed_owner
            .execution()
            .lane()
            .metadata()
            .active_invocation_count
            == 0
    );
    Ok(())
}

async fn assert_bytes(
    storage: &MutationStorage,
    environment_id: EnvironmentId,
    destination: &[u8],
) -> anyhow::Result<()> {
    for (object, expected) in [("source", &b"seed"[..]), ("destination", destination)] {
        ensure!(
            storage
                .get_raw(
                    "test",
                    "read",
                    BlobStorageNamespace::CustomStorage { environment_id },
                    &Path::new("container").join(object),
                )
                .await?
                == Some(expected.to_vec())
        );
    }
    Ok(())
}

async fn assert_exact_stock_eight(
    service: &DefaultBlobStoreService,
    limits: Arc<AtomicResourceEntry>,
    environment_id: EnvironmentId,
) -> anyhow::Result<()> {
    ensure!(
        service
            .write_data(
                limits.clone(),
                environment_id,
                "container",
                "quota-probe",
                b"24"
            )
            .await
            .map_err(anyhow::Error::msg)?
            .bytes_delta
            == 2
    );
    ensure!(matches!(
        service
            .write_data(
                limits.clone(),
                environment_id,
                "container",
                "over-cap",
                b"6"
            )
            .await,
        Err(BlobStoreError::LimitExceeded(_))
    ));
    ensure!(
        service
            .delete_object(
                limits,
                environment_id,
                "container".into(),
                "quota-probe".into()
            )
            .await
            .map_err(anyhow::Error::msg)?
            .bytes_delta
            == -2
    );
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Window {
    invocation: OplogIndex,
    root: OplogIndex,
    blob: OplogIndex,
}

fn read_window(
    entries: &[PublicOplogEntryWithIndex],
    key: &InvocationId,
    input: &TypedSchemaValue,
    finished: usize,
) -> anyhow::Result<Window> {
    let matches = {
        let key = *key;
        let input = input.clone();
        move |invocation: &PublicAgentInvocation| {
            matches!(invocation,
            PublicAgentInvocation::ExternalTool(call) if call.invocation_id == key
                && call.tool_name == "clock-race" && call.command_path == ["write-blob"] && call.input == input)
        }
    };
    OplogRules::of(entries)
        .count("PendingAgentInvocation of the key", Count::exactly(1), {
            let matches = matches.clone();
            move |entry| {
                matches!(entry, PublicOplogEntry::PendingAgentInvocation(call)
                    if matches(&call.invocation))
            }
        })
        .invocation(Key::matching(
            format!("the write-blob call of {key}"),
            matches.clone(),
        ))
        .started(Count::exactly(1))
        .finished_in_segment(Count::exactly(finished))
        .and()
        .ensure()?;
    let invocation = entries
        .iter()
        .find(|entry| {
            matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(call)
                if matches(&call.invocation))
        })
        .expect("the key's invocation started once")
        .oplog_index;
    let starts = |name: &str, parent| {
        entries
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(call)
                    if call.function_name.ends_with(name)
                        && call.parent_start_index == Some(parent) =>
                {
                    Some(entry.oplog_index)
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let roots = starts("golem::entity::invoke", invocation);
    ensure!(
        roots.len() == 1,
        "expected one actual durable tool root: {roots:?}"
    );
    let root = roots[0];
    let blobs = starts("::write_data", root);
    ensure!(
        blobs.len() == 1,
        "repair must retain the original blob Start: {blobs:?}"
    );
    let blob = blobs[0];
    for index in [root, blob] {
        let entry = entries
            .iter()
            .find(|entry| entry.oplog_index == index)
            .unwrap();
        let PublicOplogEntryAttribution::Entity(attribution) = &entry.attribution else {
            anyhow::bail!("durable root must provide real entity attribution: {entry:?}");
        };
        ensure!(attribution.invocation.start_index == root);
        ensure!(attribution.invocation.entity.kind == PublicAgentEntityKind::Tool);
        ensure!(
            attribution.invocation.entity.name == "clock-race" && attribution.ancestors.is_empty()
        );
        ensure!(attribution.invocation.call_mode == PublicEntityCallMode::Synchronous);
        ensure!(matches!(&attribution.invocation.operation,
            Some(PublicEntityInvocationOperation::Tool(operation)) if operation.command_path == ["write-blob"]));
    }
    let reads = starts("::get_container", root);
    ensure!(reads.len() == 1 && reads[0] < blob);
    ensure!(
        entries
            .call(reads[0])
            .ends
            .iter()
            .any(|end| end.oplog_index < blob)
    );
    Ok(Window {
        invocation,
        root,
        blob,
    })
}

fn assert_terminals(
    entries: &[PublicOplogEntryWithIndex],
    window: Window,
    completed: bool,
) -> anyhow::Result<()> {
    for start in [window.root, window.blob] {
        let call = entries.call(start);
        let ends = call
            .ends
            .iter()
            .map(|entry| entry.oplog_index)
            .collect::<Vec<_>>();
        ensure!(
            ends.len() == usize::from(completed),
            "wrong terminal count for {start}: {ends:?}"
        );
        ensure!(call.cancellations.is_empty());
        let delivered = call
            .deliveries
            .iter()
            .map(|entry| entry.oplog_index)
            .collect::<Vec<_>>();
        ensure!(
            delivered.len() == usize::from(completed && start == window.blob),
            "only the completed guest-facing blob write has a delivery marker for {start}: {delivered:?}"
        );
        ensure!(call.discards.is_empty());
    }
    if completed {
        let blob = entries.call(window.blob);
        let root = entries.call(window.root);
        ensure!(blob.ends[0].oplog_index < blob.deliveries[0].oplog_index);
        ensure!(blob.deliveries[0].oplog_index < root.ends[0].oplog_index);
        let finished = entries
            .iter()
            .find(|entry| {
                entry.oplog_index > window.blob
                    && matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
            })
            .context("original invocation Finished")?
            .oplog_index;
        ensure!(
            entries
                .call(window.root)
                .ends
                .iter()
                .chain(&entries.call(window.blob).ends)
                .all(|entry| entry.oplog_index < finished)
        );
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct OplogSnapshot {
    raw: Vec<OplogEntry>,
    public: Vec<PublicOplogEntryWithIndex>,
    payloads: Vec<(OplogIndex, RecordedPayload)>,
}

#[derive(Clone, Debug, PartialEq)]
enum RecordedPayload {
    Invocation(Box<AgentInvocationPayload>),
    Result(Box<AgentInvocationResult>),
    Request(Box<HostRequest>),
    Response(Box<HostResponse>),
}

async fn capture_snapshot(
    executor: &TestWorkerExecutor,
    id: &AgentId,
    oplog: Arc<dyn Oplog>,
) -> anyhow::Result<OplogSnapshot> {
    let public = executor
        .get_oplog(
            &OwnedAgentId::new(executor.context.default_environment_id, id),
            OplogIndex::INITIAL,
        )
        .await?;
    // This reads the stored service, not the live actor's buffered objects. Keep the full
    // raw snapshot even if an append advanced its tip after the public query.
    let raw = executor.stored_oplog(id).await;
    let mut payloads = Vec::new();
    for (offset, entry) in raw.iter().enumerate() {
        let payload = match entry {
            OplogEntry::AgentInvocationStarted {
                operation, payload, ..
            }
            | OplogEntry::PendingAgentInvocation {
                operation, payload, ..
            } => Some(RecordedPayload::Invocation(Box::new(
                oplog
                    .download_request(operation.as_ref().clone(), payload.clone())
                    .await
                    .map_err(anyhow::Error::msg)?,
            ))),
            OplogEntry::AgentInvocationFinished {
                invocation_id,
                result,
                tool_contract,
                ..
            } => Some(RecordedPayload::Result(Box::new(
                resolve_finished_result(
                    &oplog,
                    id,
                    OplogIndex::from_u64(offset as u64 + 1),
                    *invocation_id,
                    result.clone(),
                    *tool_contract,
                )
                .await?,
            ))),
            OplogEntry::Start {
                request: Some(request),
                ..
            } => Some(RecordedPayload::Request(Box::new(
                oplog
                    .download_payload(request.clone())
                    .await
                    .map_err(anyhow::Error::msg)?,
            ))),
            OplogEntry::End {
                response: Some(response),
                ..
            }
            | OplogEntry::Cancelled {
                partial: Some(response),
                ..
            } => Some(RecordedPayload::Response(Box::new(
                oplog
                    .download_payload(response.clone())
                    .await
                    .map_err(anyhow::Error::msg)?,
            ))),
            _ => None,
        };
        if let Some(payload) = payload {
            payloads.push((record_index(offset), payload));
        }
    }
    let snapshot = OplogSnapshot {
        raw,
        public,
        payloads,
    };
    validate_public_projection(&snapshot)?;
    Ok(snapshot)
}

fn record_index(offset: usize) -> OplogIndex {
    OplogIndex::from_u64(OplogIndex::INITIAL.as_u64() + offset as u64)
}

fn assert_prefix(prefix: &OplogSnapshot, entries: &OplogSnapshot) -> anyhow::Result<()> {
    validate_public_projection(prefix)?;
    validate_public_projection(entries)?;
    ensure!(
        entries.raw.len() >= prefix.raw.len(),
        "stored prefix lost records"
    );
    for (offset, (expected, actual)) in prefix.raw.iter().zip(&entries.raw).enumerate() {
        ensure!(
            expected == actual,
            "stored oplog prefix changed at {}: expected={expected:#?}, actual={actual:#?}",
            record_index(offset)
        );
    }
    ensure!(
        entries.payloads.len() >= prefix.payloads.len(),
        "stored prefix lost payloads"
    );
    ensure!(
        prefix.payloads.as_slice() == &entries.payloads[..prefix.payloads.len()],
        "hydrated invocation or host-call payload prefix changed"
    );
    ensure!(
        entries.public.len() >= prefix.public.len(),
        "public prefix lost records"
    );
    for (expected, actual) in prefix.public.iter().zip(&entries.public) {
        ensure!(expected.oplog_index == actual.oplog_index);
        ensure!(
            expected.attribution == actual.attribution,
            "public attribution changed at {}",
            expected.oplog_index
        );
        ensure!(
            expected.entry == actual.entry,
            "public entry changed at {}",
            expected.oplog_index
        );
    }
    Ok(())
}

fn assert_snapshots_equal(expected: &OplogSnapshot, actual: &OplogSnapshot) -> anyhow::Result<()> {
    ensure!(
        expected.raw.len() == actual.raw.len(),
        "stored oplog length changed"
    );
    ensure!(
        expected.public.len() == actual.public.len(),
        "public oplog length changed"
    );
    ensure!(expected.payloads.len() == actual.payloads.len());
    assert_prefix(expected, actual)
}

fn recorded_attributes(attributes: &AttributeMap) -> Vec<PublicAttribute> {
    attributes
        .0
        .iter()
        .map(|(key, value)| PublicAttribute {
            key: key.clone(),
            value: value.clone().into(),
        })
        .collect()
}

fn assert_context_projection(
    recorded: &[SpanData],
    public: &[Vec<PublicSpanData>],
) -> anyhow::Result<()> {
    ensure!(
        encode_span_data(recorded) == public,
        "invocation context changed"
    );
    Ok(())
}

fn invocation_context(invocation: &PublicAgentInvocation) -> Option<&[Vec<PublicSpanData>]> {
    match invocation {
        PublicAgentInvocation::AgentInitialization(call) => Some(&call.invocation_context),
        PublicAgentInvocation::AgentMethodInvocation(call) => Some(&call.invocation_context),
        PublicAgentInvocation::ExternalTool(call) => Some(&call.invocation_context),
        _ => None,
    }
}

fn assert_span_projection(
    recorded: &SpanStarted,
    public: &PublicSpanStarted,
) -> anyhow::Result<()> {
    ensure!(
        (
            &recorded.span_id,
            &recorded.trace_id,
            &recorded.trace_states,
            &recorded.parent_span_id,
            recorded.started_at,
        ) == (
            &public.span_id,
            &public.trace_id,
            &public.trace_states,
            &public.parent_span_id,
            public.started_at,
        ),
        "span opening facts changed"
    );
    let kind = match &recorded.kind {
        SpanKind::Internal => PublicSpanKind::Internal,
        SpanKind::Client => PublicSpanKind::Client,
        SpanKind::Server => PublicSpanKind::Server,
    };
    ensure!(kind == public.kind && recorded.links.len() == public.links.len());
    for (expected, actual) in recorded.links.iter().zip(&public.links) {
        ensure!(
            (
                &expected.trace_id,
                &expected.span_id,
                &expected.trace_states
            ) == (&actual.trace_id, &actual.span_id, &actual.trace_states)
        );
    }
    ensure!(
        recorded_attributes(&recorded.attributes) == public.attributes,
        "span opening attributes changed"
    );
    Ok(())
}

fn validate_public_projection(snapshot: &OplogSnapshot) -> anyhow::Result<()> {
    ensure!(
        snapshot.raw.len() >= snapshot.public.len(),
        "public tip exceeds stored tip"
    );
    for (offset, public) in snapshot.public.iter().enumerate() {
        ensure!(
            public.oplog_index == record_index(offset),
            "public index continuity changed"
        );
        match (&snapshot.raw[offset], &public.entry) {
            (OplogEntry::Start { span_started, .. }, PublicOplogEntry::Start(call)) => {
                match (span_started, &call.span_started) {
                    (Some(recorded), Some(public)) => assert_span_projection(recorded, public)?,
                    (None, None) => {}
                    _ => anyhow::bail!("span opening presence changed"),
                }
            }
            (
                OplogEntry::End {
                    span_attributes, ..
                },
                PublicOplogEntry::End(call),
            ) => match (span_attributes, &call.span_attributes) {
                (Some(recorded), Some(public)) => {
                    ensure!(recorded.span_id == public.span_id);
                    ensure!(
                        recorded_attributes(&recorded.attributes) == public.attributes,
                        "span attribute update changed"
                    );
                }
                (None, None) => {}
                _ => anyhow::bail!("span attribute update presence changed"),
            },
            (
                OplogEntry::AgentInvocationStarted {
                    invocation_context: recorded,
                    ..
                },
                PublicOplogEntry::AgentInvocationStarted(call),
            ) => {
                if let Some(public) = invocation_context(&call.invocation) {
                    assert_context_projection(recorded, public)?;
                }
            }
            (
                OplogEntry::PendingAgentInvocation {
                    invocation_context: recorded,
                    ..
                },
                PublicOplogEntry::PendingAgentInvocation(call),
            ) => {
                if let Some(public) = invocation_context(&call.invocation) {
                    assert_context_projection(recorded, public)?;
                }
            }
            (
                OplogEntry::Start { .. }
                | OplogEntry::End { .. }
                | OplogEntry::AgentInvocationStarted { .. }
                | OplogEntry::PendingAgentInvocation { .. },
                _,
            ) => {
                anyhow::bail!("public entry kind differs from the recorded entry");
            }
            _ => {}
        }
    }
    Ok(())
}

mod oracle;
