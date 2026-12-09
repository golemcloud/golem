use super::support::{
    CALLER_AGENT_TYPE, DisposalScheduleComponentService, StreamEvidence, component_wasm_bytes,
    extracted_metadata, is_start_of, rust_provider_deployment,
};
use super::*;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::card::parse_polymorphic_permission;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::payload::types::SerializableRdbmsTransactionTerminal;
use golem_common::model::oplog::{HostResponse, OplogPayload};
use golem_service_base::storage::blob::{BlobStorageNamespace, NormalizedBlobPath};
use golem_test_framework::components::rdb::docker_postgres::DockerPostgresRdb;
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use golem_worker_executor::services::oplog::OplogOps;
use golem_worker_executor_test_utils::{
    BlobStorageDecorator, BlobStorageInner, WrappedBlobStorage, assert_worker_error,
};
use sqlx::PgPool;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use test_r::{test, test_dep};
use tokio::sync::Notify;

#[test_dep(scope = Shared)]
async fn postgres_drop() -> DockerPostgresRdb {
    DockerPostgresRdb::new(&uuid::Uuid::new_v4().to_string(), false).await
}

#[test]
#[timeout("3m")]
async fn trapped_tool_transaction_drop_survives_replay_store_disposal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres_drop: &DockerPostgresRdb,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_drop_disposal(
        last_unique_id,
        deps,
        postgres_drop,
        provider,
        caller,
        "drop",
        false,
    )
    .await
}

#[test]
#[timeout("3m")]
async fn trapped_tool_transaction_drop_retains_terminal_read_failure_after_disposal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres_drop: &DockerPostgresRdb,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_drop_disposal(
        last_unique_id,
        deps,
        postgres_drop,
        provider,
        caller,
        "drop",
        true,
    )
    .await
}

#[test]
#[timeout("3m")]
async fn trapped_tool_partial_cursor_rolls_back_after_store_disposal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres_drop: &DockerPostgresRdb,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_drop_disposal(
        last_unique_id,
        deps,
        postgres_drop,
        provider,
        caller,
        "cursor-drop",
        false,
    )
    .await
}

#[test]
#[timeout("3m")]
async fn trapped_tool_partial_cursor_retains_selected_commit_after_store_disposal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres_drop: &DockerPostgresRdb,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_drop_disposal(
        last_unique_id,
        deps,
        postgres_drop,
        provider,
        caller,
        "cursor-commit",
        false,
    )
    .await
}

#[test]
#[timeout("3m")]
async fn trapped_tool_selected_commit_retains_terminal_read_failure_after_disposal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres_drop: &DockerPostgresRdb,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_drop_disposal(
        last_unique_id,
        deps,
        postgres_drop,
        provider,
        caller,
        "cursor-commit",
        true,
    )
    .await
}

async fn transaction_drop_disposal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres_drop: &DockerPostgresRdb,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    behavior: &str,
    fail_terminal_read: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let schedule = Arc::new(AtomicUsize::new(0));
    let terminal_read = Arc::new(TerminalReadGate::default());
    let bytes = component_wasm_bytes(deps, provider).await?;
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        wrap_component_service: Some(DisposalScheduleComponentService::wrapper(
            bytes,
            schedule.clone(),
        )),
        wrap_blob_storage: Some(terminal_read.clone().wrap_blob_storage()),
        configure: Some(Arc::new(|config| {
            config.oplog.max_payload_size = 0;
            config.retry.max_attempts = 0;
            config.rdbms.query.query_batch = 2;
            config.oplog.default_snapshotting = SnapshotPolicy::Disabled;
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
        .name("gc-disposal-provider")
        .store()
        .await?;
    let component = executor
        .component_dep(&context.default_environment_id, caller)
        // The tool uses its caller's wallet for the trusted nextval sequence probe.
        .grant(
            CALLER_AGENT_TYPE,
            [
                parse_polymorphic_permission("rdbms(?env) @ * : unanalyzed : database(postgres)")
                    .unwrap(),
            ],
        )
        .store()
        .await?;
    let metadata = extracted_metadata(deps, &provider.wasm_name).await?;
    environment_state.set_tool_deployment(
        context.default_environment_id,
        component.id,
        component.revision,
        Some(
            rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
                .provider_name("golem-it:tool-streaming-rust-provider")
                .bound_to(CALLER_AGENT_TYPE)
                .build(),
        ),
    );
    let database = DropDatabase::create(postgres_drop).await?;
    let agent = agent_key!(CALLER_AGENT_TYPE, "rdbms-drop-trap");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;

    let trapped = record_trapped_transaction(
        &executor,
        &component,
        &worker,
        &agent,
        &database,
        &terminal_read,
        behavior,
    )
    .await?;

    drop(executor);
    schedule.store(1, Ordering::SeqCst);
    terminal_read
        .armed
        .store(fail_terminal_read, Ordering::SeqCst);
    let executor = start_with_overrides(deps, &context, overrides).await?;

    replay_after_disposal(
        &executor,
        &component,
        &worker,
        &agent,
        &terminal_read,
        trapped.entity,
        fail_terminal_read,
    )
    .await?;
    assert_retained_history(
        &executor,
        &worker,
        &trapped,
        &database,
        behavior,
        fail_terminal_read,
    )
    .await?;
    executor.delete_worker(&worker).await?;
    Ok(())
}

/// The Postgres table and effect sequence of one test run.
struct DropDatabase {
    address: String,
    pool: PgPool,
    table: String,
}

impl DropDatabase {
    async fn create(postgres: &DockerPostgresRdb) -> anyhow::Result<Self> {
        let address = postgres.public_connection_string();
        let pool = PgPool::connect(&address).await?;
        let table = format!("trapped_drop_{}", uuid::Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE SEQUENCE {table}_effects"))
            .execute(&pool)
            .await?;
        sqlx::query(&format!("CREATE TABLE {table} (id BIGINT)"))
            .execute(&pool)
            .await?;
        Ok(Self {
            address,
            pool,
            table,
        })
    }

    async fn row_count(&self) -> anyhow::Result<i64> {
        let table = &self.table;
        let rows: (i64,) = sqlx::query_as(&format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(&self.pool)
            .await?;
        Ok(rows.0)
    }

    /// The `last_value` and `is_called` of the effect sequence.
    async fn effects(&self) -> anyhow::Result<(i64, bool)> {
        let table = &self.table;
        Ok(sqlx::query_as(&format!(
            "SELECT last_value, is_called FROM {table}_effects"
        ))
        .fetch_one(&self.pool)
        .await?)
    }
}

/// The trapped tool call and its transaction, with the stored oplog after the live run.
struct TrappedTransaction {
    /// The `Start` of the isolated tool entity that trapped.
    entity: OplogIndex,
    /// The `Start` of the transaction scope.
    transaction: OplogIndex,
    before: Vec<OplogEntry>,
}

impl TrappedTransaction {
    /// The `End` entries of the transaction and of the trapped entity in `history`.
    fn terminals(&self, history: &[OplogEntry]) -> Vec<OplogEntry> {
        history
            .iter()
            .filter(|entry| {
                matches!(entry, OplogEntry::End { start_index, .. }
                    if *start_index == self.transaction || *start_index == self.entity)
            })
            .cloned()
            .collect()
    }
}

/// The tool inserts a row and traps with its transaction and optional partial cursor retained.
/// Store cleanup rolls back unless the guest selected Commit before trapping.
async fn record_trapped_transaction(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    worker: &OwnedAgentId,
    agent: &ParsedAgentKey,
    database: &DropDatabase,
    terminal_read: &TerminalReadGate,
    behavior: &str,
) -> anyhow::Result<TrappedTransaction> {
    let mut disposed = executor.probe_entity_store_disposal(&worker.agent_id);
    let evidence: StreamEvidence = executor
        .invoke_and_await_agent(
            component,
            agent,
            "collect",
            data_value!(
                format!(
                    "rdbms-drop-trap:{behavior}|{}|{}",
                    database.address, database.table
                ),
                Vec::<u8>::new(),
                1u32
            ),
        )
        .await?
        .into_typed()?;
    assert!(
        evidence.completion.contains("Failed") || evidence.completion.contains("RemoteInternal"),
        "{evidence:?}"
    );
    assert_eq!(
        evidence.output, b"transaction-ready",
        "the tool reached the intended trap after preparing its transaction and cursor"
    );
    let entity = within(
        SETTLE_TIMEOUT,
        "the disposal of the live trapped Store",
        disposed.recv(),
    )
    .await?
    .expect("live trapped Store disposed");

    let public = executor.get_oplog(worker, OplogIndex::INITIAL).await?;
    let trapped = public
        .call(entity)
        .ends
        .into_iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::End(end) => end.response.as_ref(),
            _ => None,
        })
        .expect("isolated tool terminal");
    let trapped = PublicToolOperationTerminal::from_value(trapped.value())?;
    assert_eq!(
        trapped.body_execution,
        SerializableEntityBodyExecution::Trapped
    );
    let transaction = public
        .first_index_of(|entry| is_start_of(entry, "<scope:transaction>"))
        .expect("transaction scope");

    let before = executor.stored_oplog(&worker.agent_id).await;
    let terminal_payload = before
        .iter()
        .find_map(|entry| match entry {
            OplogEntry::End {
                start_index,
                response: Some(payload),
                ..
            } if *start_index == transaction => Some(payload.clone()),
            _ => None,
        })
        .expect("transaction terminal");
    let active = executor.active_agent(worker).await.expect("active caller");
    let HostResponse::GolemRdbmsTransactionTerminal(terminal) = active
        .execution()
        .oplog()
        .download_payload(terminal_payload)
        .await
        .map_err(anyhow::Error::msg)?
    else {
        panic!("expected transaction terminal");
    };
    match behavior {
        "cursor-commit" => assert!(matches!(
            terminal.outcome,
            SerializableRdbmsTransactionTerminal::Commit(Ok(()))
        )),
        _ => assert!(matches!(
            terminal.outcome,
            SerializableRdbmsTransactionTerminal::Drop(Ok(()))
        )),
    }
    let terminal_path = before
        .iter()
        .find_map(|entry| match entry {
            OplogEntry::End {
                start_index,
                response:
                    Some(OplogPayload::External {
                        payload_id,
                        md5_hash,
                        ..
                    }),
                ..
            } if *start_index == transaction => Some(PathBuf::from(format!(
                "{}/{}",
                hex::encode(md5_hash),
                payload_id.0
            ))),
            _ => None,
        })
        .expect("transaction terminal uses external storage");
    terminal_read.path.set(terminal_path).unwrap();
    let trapped = TrappedTransaction {
        entity,
        transaction,
        before,
    };
    for start in [trapped.transaction, trapped.entity] {
        assert_eq!(
            trapped
                .before
                .iter()
                .filter(|entry| matches!(entry,
                    OplogEntry::End { start_index, .. } if *start_index == start
                ))
                .count(),
            1,
            "transaction and isolated trap each settle once"
        );
    }

    assert_eq!(
        database.row_count().await?,
        i64::from(behavior == "cursor-commit")
    );
    assert_eq!(
        database.effects().await?,
        (1, true),
        "Postgres sequences count even rolled-back inserts"
    );
    Ok(trapped)
}

/// The restarted executor replays the trapped call and disposes the replayed Store of `entity`.
/// With `fail_terminal_read`, the retained cleanup reads the transaction terminal after the Store
/// disposal, and the invocation fails with that read failure.
async fn replay_after_disposal(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    worker: &OwnedAgentId,
    agent: &ParsedAgentKey,
    terminal_read: &TerminalReadGate,
    entity: OplogIndex,
    fail_terminal_read: bool,
) -> anyhow::Result<()> {
    let mut disposed = executor.probe_entity_store_disposal(&worker.agent_id);
    let invocation =
        executor.invoke_and_await_agent(component, agent, "replay_probe", data_value!());
    if fail_terminal_read {
        let release = async {
            within(
                SETTLE_TIMEOUT,
                "the first read of the transaction terminal",
                terminal_read.entered.notified(),
            )
            .await?;
            let settled = executor.probe_entity_settlement_access(&worker.agent_id, entity);
            terminal_read.reconstruct.notify_one();
            within(
                SETTLE_TIMEOUT,
                "the settlement access of the trapped entity",
                settled,
            )
            .await??;
            terminal_read.release.notify_one();
            Ok::<_, anyhow::Error>(())
        };
        let (result, released) = tokio::join!(invocation, release);
        released?;
        assert!(
            terminal_read.failed.load(Ordering::SeqCst),
            "retained cleanup must finish the storage read after Store disposal"
        );
        let error = result.expect_err("retained cleanup must propagate the terminal read failure");
        assert_worker_error!(
            error,
            WorkerExecutorError::InvocationFailed { error, .. }
                if error.message().contains("payload backend failure"),
            "the invocation fails with the terminal read failure"
        );
        terminal_read.armed.store(false, Ordering::SeqCst);
    } else {
        let result: String = invocation.await?.into_typed()?;
        assert_eq!(result, "replayed");
    }
    assert_eq!(
        within(
            SETTLE_TIMEOUT,
            "the disposal of the replayed Store",
            disposed.recv()
        )
        .await?,
        Some(entity)
    );
    Ok(())
}

/// Replay keeps the stored history and the original terminals, and does not repeat the insert.
/// A failed terminal read is recorded as an `Error` that retries from the transaction `Start`.
async fn assert_retained_history(
    executor: &TestWorkerExecutor,
    worker: &OwnedAgentId,
    trapped: &TrappedTransaction,
    database: &DropDatabase,
    behavior: &str,
    fail_terminal_read: bool,
) -> anyhow::Result<()> {
    let before = &trapped.before;
    let after = executor.stored_oplog(&worker.agent_id).await;
    assert_eq!(&after[..before.len()], before.as_slice());
    if fail_terminal_read {
        assert!(
            after[before.len()..].iter().any(|entry| matches!(
                entry,
                OplogEntry::Error { retry_from, .. } if *retry_from == trapped.transaction
            )),
            "retained cleanup failure belongs to the original transaction Start"
        );
    }
    assert_eq!(
        trapped.terminals(&after),
        trapped.terminals(before),
        "retain the exact original transaction and trap terminals"
    );
    assert_eq!(
        database.effects().await?,
        (1, true),
        "completed replay must not execute the insert again"
    );
    assert_eq!(
        database.row_count().await?,
        i64::from(behavior == "cursor-commit")
    );
    Ok(())
}

const TERMINAL_READ_FAILURE: &str = "transaction terminal storage unavailable after Store disposal";

#[derive(Debug, Default)]
struct TerminalReadGate {
    path: OnceLock<PathBuf>,
    armed: AtomicBool,
    failed: AtomicBool,
    reads: AtomicUsize,
    entered: Notify,
    reconstruct: Notify,
    release: Notify,
}

#[async_trait::async_trait]
impl BlobStorageDecorator for TerminalReadGate {
    async fn get_raw_at(
        &self,
        inner: &WrappedBlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        let terminal = matches!(&namespace, BlobStorageNamespace::OplogPayload { .. })
            && self
                .path
                .get()
                .is_some_and(|terminal| terminal.as_path() == path.as_ref());
        let bytes = inner
            .get_raw_at(target_label, op_label, namespace, path)
            .await?;
        if terminal && self.armed.load(Ordering::SeqCst) {
            if self.reads.fetch_add(1, Ordering::SeqCst) == 0 {
                // Install the settlement observer after the Store exists, before the guest
                // receives its reconstructed transaction handle.
                self.entered.notify_one();
                self.reconstruct.notified().await;
            } else {
                // Guest settlement stops driving accessor tasks. The retained context must
                // finish this read; dropping the pending table would silently lose its error.
                self.release.notified().await;
                self.failed.store(true, Ordering::SeqCst);
                anyhow::bail!(TERMINAL_READ_FAILURE);
            }
        }
        Ok(bytes)
    }
}
