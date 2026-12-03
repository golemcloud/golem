use super::*;
use anyhow::{Context as _, ensure};
use golem_common::model::InterruptKind;
use golem_common::model::agent::AgentMode;
use golem_common::model::oplog::OplogEntry;
use golem_common::model::{RdbmsPoolKey, TransactionId};
use golem_common::schema::TypedSchemaValue;
use golem_test_framework::dsl::{AgentResult, GATE_TIMEOUT, spin_until, within};
use golem_test_framework::oplog::{Count, OplogRules, OplogView};
use golem_worker_executor::services::key_value::KeyValueService;
use golem_worker_executor::services::rdbms::ignite::IgniteType;
use golem_worker_executor::services::rdbms::mysql::MysqlType;
use golem_worker_executor::services::rdbms::postgres::{PostgresType, types::DbValue};
use golem_worker_executor::services::rdbms::{
    DbResult, DbResultStream, DbTransaction, Rdbms, RdbmsError, RdbmsService, RdbmsStatus,
    RdbmsTransactionStatus,
};
use test_r::test;
use tokio::sync::Notify;
use tokio_util::task::AbortOnDropHandle;

use crate::api::interruption::support::{
    ACCRUAL_SETTLE, QuotaHarness, QuotaSetup, QuotaTarget, Resource, ensure_ephemeral_stop_error,
    raw_history, stop_when_idle,
};

const ADDRESS: &str = "postgres://completion:completion@localhost/completion";
const IDLE: usize = 0;
const PENDING: usize = 1;
const RETURNED: usize = 2;
const DROPPED: usize = 3;

struct ProviderGate {
    started: AtomicBool,
    state: AtomicUsize,
    pending: Notify,
    release: Semaphore,
}

impl Default for ProviderGate {
    fn default() -> Self {
        Self {
            started: AtomicBool::new(false),
            state: AtomicUsize::new(IDLE),
            pending: Notify::new(),
            release: Semaphore::new(0),
        }
    }
}

struct PendingProvider<'a> {
    gate: &'a ProviderGate,
    returned: bool,
}

impl Drop for PendingProvider<'_> {
    fn drop(&mut self) {
        if !self.returned {
            self.gate.state.store(DROPPED, Ordering::SeqCst);
        }
    }
}

impl ProviderGate {
    async fn run<F: Future>(&self, work: F) -> F::Output {
        if self.started.swap(true, Ordering::SeqCst) {
            return work.await;
        }
        let mut guard = PendingProvider {
            gate: self,
            returned: false,
        };
        let mut acquire = std::pin::pin!(self.release.acquire());
        futures::future::poll_fn(|cx| {
            let result = acquire.as_mut().poll(cx);
            if result.is_pending()
                && self
                    .state
                    .compare_exchange(IDLE, PENDING, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            {
                self.pending.notify_one();
            }
            result
        })
        .await
        .unwrap()
        .forget();
        let result = work.await;
        guard.returned = true;
        self.state.store(RETURNED, Ordering::SeqCst);
        result
    }

    async fn wait_pending(&self) -> anyhow::Result<()> {
        within(
            GATE_TIMEOUT,
            "provider did not report its first Poll::Pending",
            self.pending.notified(),
        )
        .await?;
        ensure!(self.state.load(Ordering::SeqCst) == PENDING);
        Ok(())
    }
}

#[derive(Default)]
struct ProviderState {
    call: ProviderGate,
    cleanup: ProviderGate,
    effects: Mutex<Vec<String>>,
    starts: Mutex<Vec<String>>,
    transaction_status: Mutex<Option<RdbmsTransactionStatus>>,
}

impl ProviderState {
    fn effect(&self, name: &str) {
        self.effects.lock().unwrap().push(name.to_string());
    }
    fn start(&self, name: &str) {
        self.starts.lock().unwrap().push(name.to_string());
    }
    fn effects(&self) -> Vec<String> {
        self.effects.lock().unwrap().clone()
    }
    fn starts(&self) -> Vec<String> {
        self.starts.lock().unwrap().clone()
    }
    fn release_all(&self) {
        self.call.release.add_permits(10);
        self.cleanup.release.add_permits(10);
    }
}

struct ReleaseProviders(Arc<ProviderState>);

impl Drop for ReleaseProviders {
    fn drop(&mut self) {
        self.0.release_all();
    }
}

struct GatedKv {
    inner: Arc<dyn KeyValueService>,
    state: Arc<ProviderState>,
}

#[async_trait]
impl KeyValueService for GatedKv {
    async fn set(
        &self,
        env: EnvironmentId,
        bucket: String,
        key: String,
        value: Vec<u8>,
    ) -> anyhow::Result<()> {
        self.state.start(&key);
        let work = async {
            self.inner.set(env, bucket, key.clone(), value).await?;
            self.state.effect(&key);
            Ok(())
        };
        if key == "first" {
            self.state.call.run(work).await
        } else {
            work.await
        }
    }
    async fn get(
        &self,
        env: EnvironmentId,
        bucket: String,
        key: String,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        self.inner.get(env, bucket, key).await
    }
    async fn delete(&self, env: EnvironmentId, bucket: String, key: String) -> anyhow::Result<()> {
        self.inner.delete(env, bucket, key).await
    }
    async fn delete_many(
        &self,
        env: EnvironmentId,
        bucket: String,
        keys: Arc<[String]>,
    ) -> anyhow::Result<()> {
        self.inner.delete_many(env, bucket, keys).await
    }
    async fn exists(
        &self,
        env: EnvironmentId,
        bucket: String,
        key: String,
    ) -> anyhow::Result<bool> {
        self.inner.exists(env, bucket, key).await
    }
    async fn get_keys(&self, env: EnvironmentId, bucket: String) -> anyhow::Result<Vec<String>> {
        self.inner.get_keys(env, bucket).await
    }
    async fn get_many(
        &self,
        env: EnvironmentId,
        bucket: String,
        keys: Arc<[String]>,
    ) -> anyhow::Result<Vec<Option<Vec<u8>>>> {
        self.inner.get_many(env, bucket, keys).await
    }
    async fn set_many(
        &self,
        env: EnvironmentId,
        bucket: String,
        values: Arc<[(String, Vec<u8>)]>,
    ) -> anyhow::Result<()> {
        self.inner.set_many(env, bucket, values).await
    }
}

struct ScriptedService {
    inner: Arc<dyn RdbmsService>,
    postgres: Arc<ScriptedPostgres>,
}

impl RdbmsService for ScriptedService {
    fn postgres(&self) -> Arc<dyn Rdbms<PostgresType>> {
        self.postgres.clone()
    }
    fn mysql(&self) -> Arc<dyn Rdbms<MysqlType>> {
        self.inner.mysql()
    }
    fn ignite(&self) -> Arc<dyn Rdbms<IgniteType>> {
        self.inner.ignite()
    }
}

struct ScriptedPostgres {
    state: Arc<ProviderState>,
}

fn unexpected(operation: &str) -> RdbmsError {
    RdbmsError::Other(format!(
        "unexpected scripted provider operation: {operation}"
    ))
}

fn statement_name(statement: &str) -> Result<&'static str, RdbmsError> {
    match statement {
        "INSERT INTO public.completion_effects (label) VALUES ('first')" => Ok("first"),
        "INSERT INTO public.completion_effects (label) VALUES ('second')" => Ok("second"),
        "INSERT INTO public.completion_effects (label) VALUES ('tx-statement')" => {
            Ok("tx-statement")
        }
        _ => Err(unexpected("statement")),
    }
}

#[async_trait]
impl Rdbms<PostgresType> for ScriptedPostgres {
    async fn create(&self, address: &str, _agent: &AgentId) -> Result<RdbmsPoolKey, RdbmsError> {
        RdbmsPoolKey::from(address).map_err(RdbmsError::ConnectionFailure)
    }
    async fn exists(&self, _key: &RdbmsPoolKey, _agent: &AgentId) -> bool {
        true
    }
    async fn remove(&self, _key: &RdbmsPoolKey, _agent: &AgentId) -> bool {
        true
    }
    async fn execute(
        &self,
        _key: &RdbmsPoolKey,
        _agent: &AgentId,
        statement: &str,
        _params: Vec<DbValue>,
    ) -> Result<u64, RdbmsError> {
        let name = statement_name(statement)?;
        self.state.start(name);
        let work = async {
            self.state.effect(name);
            Ok(1)
        };
        if name == "first" {
            self.state.call.run(work).await
        } else {
            work.await
        }
    }
    async fn query(
        &self,
        _key: &RdbmsPoolKey,
        _agent: &AgentId,
        _statement: &str,
        _params: Vec<DbValue>,
    ) -> Result<DbResult<PostgresType>, RdbmsError> {
        Err(unexpected("query"))
    }
    async fn query_stream(
        &self,
        _key: &RdbmsPoolKey,
        _agent: &AgentId,
        _statement: &str,
        _params: Vec<DbValue>,
    ) -> Result<Arc<dyn DbResultStream<PostgresType> + Send + Sync>, RdbmsError> {
        Err(unexpected("query-stream"))
    }
    async fn begin_transaction(
        &self,
        _key: &RdbmsPoolKey,
        _agent: &AgentId,
    ) -> Result<Arc<dyn DbTransaction<PostgresType> + Send + Sync>, RdbmsError> {
        *self.state.transaction_status.lock().unwrap() = Some(RdbmsTransactionStatus::InProgress);
        Ok(Arc::new(ScriptedTransaction {
            state: self.state.clone(),
        }))
    }
    async fn get_transaction_status(
        &self,
        _key: &RdbmsPoolKey,
        _agent: &AgentId,
        _tx: &TransactionId,
    ) -> Result<RdbmsTransactionStatus, RdbmsError> {
        Ok(self
            .state
            .transaction_status
            .lock()
            .unwrap()
            .clone()
            .unwrap_or(RdbmsTransactionStatus::NotFound))
    }
    async fn cleanup_transaction(
        &self,
        _key: &RdbmsPoolKey,
        _agent: &AgentId,
        _tx: &TransactionId,
    ) -> Result<(), RdbmsError> {
        self.state.start("cleanup");
        self.state
            .cleanup
            .run(async {
                self.state.effect("cleanup");
                Ok(())
            })
            .await
    }
    async fn status(&self) -> RdbmsStatus {
        RdbmsStatus {
            pools: HashMap::new(),
        }
    }
}

struct ScriptedTransaction {
    state: Arc<ProviderState>,
}

#[async_trait]
impl DbTransaction<PostgresType> for ScriptedTransaction {
    fn transaction_id(&self) -> TransactionId {
        TransactionId::new("completion-transaction")
    }
    async fn execute(&self, statement: &str, _params: Vec<DbValue>) -> Result<u64, RdbmsError> {
        let name = statement_name(statement)?;
        self.state.start(name);
        self.state.effect(name);
        Ok(1)
    }
    async fn query(
        &self,
        _statement: &str,
        _params: Vec<DbValue>,
    ) -> Result<DbResult<PostgresType>, RdbmsError> {
        Err(unexpected("transaction-query"))
    }
    async fn query_stream(
        &self,
        _statement: &str,
        _params: Vec<DbValue>,
    ) -> Result<Arc<dyn DbResultStream<PostgresType> + Send + Sync>, RdbmsError> {
        Err(unexpected("transaction-query-stream"))
    }
    async fn pre_commit(&self) -> Result<(), RdbmsError> {
        self.state.effect("pre-commit");
        Ok(())
    }
    async fn pre_rollback(&self) -> Result<(), RdbmsError> {
        Err(unexpected("pre-rollback"))
    }
    async fn commit(&self) -> Result<(), RdbmsError> {
        self.state.start("commit");
        self.state
            .call
            .run(async {
                self.state.effect("commit");
                *self.state.transaction_status.lock().unwrap() =
                    Some(RdbmsTransactionStatus::Committed);
                Ok(())
            })
            .await
    }
    async fn rollback(&self) -> Result<(), RdbmsError> {
        Err(unexpected("rollback"))
    }
    async fn rollback_if_open(&self) -> Result<(), RdbmsError> {
        Err(unexpected("rollback-if-open"))
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Operation {
    Keyvalue,
    Execute,
    Commit,
}

macro_rules! case {
    ($name:ident, $operation:ident, $mode:ident) => {
        #[test]
        #[timeout("2m")]
        async fn $name(
            last_unique_id: &LastUniqueId,
            deps: &WorkerExecutorTestDependencies,
            #[tagged_as("host_api_tests")] fixture: &PrecompiledComponent,
            _tracing: &Tracing,
        ) -> anyhow::Result<()> {
            completion_stop(
                last_unique_id,
                deps,
                fixture,
                Operation::$operation,
                AgentMode::$mode,
            )
            .await
        }
    };
}
case!(
    durable_keyvalue_completion_then_quota_stop,
    Keyvalue,
    Durable
);
case!(
    ephemeral_keyvalue_completion_then_quota_stop,
    Keyvalue,
    Ephemeral
);
case!(durable_rdbms_completion_then_quota_stop, Execute, Durable);
case!(
    ephemeral_rdbms_completion_then_quota_stop,
    Execute,
    Ephemeral
);
case!(
    durable_entered_commit_finishes_cleanup_before_quota_stop,
    Commit,
    Durable
);

/// A provider call that a memory quota stop meets after the provider entered it.
struct CompletionStop {
    quota: QuotaHarness,
    state: Arc<ProviderState>,
    operation: Operation,
    method: &'static str,
    component: ComponentDto,
    name: ParsedAgentKey,
    key: IdempotencyKey,
    input: TypedSchemaValue,
    target: QuotaTarget,
    invocation: AbortOnDropHandle<anyhow::Result<AgentResult>>,
    refreshes: Vec<AbortOnDropHandle<()>>,
}

async fn completion_stop(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    operation: Operation,
    mode: AgentMode,
) -> anyhow::Result<()> {
    let state = Arc::new(ProviderState::default());
    let release_providers = ReleaseProviders(state.clone());
    let quota = QuotaSetup::metering_only(Resource::Memory)
        .overrides(TestExecutorOverrides {
            wrap_key_value_service: Some(Arc::new({
                let state = state.clone();
                move |inner| {
                    Arc::new(GatedKv {
                        inner,
                        state: state.clone(),
                    })
                }
            })),
            wrap_rdbms_service: Some(Arc::new({
                let state = state.clone();
                move |inner| {
                    Arc::new(ScriptedService {
                        inner,
                        postgres: Arc::new(ScriptedPostgres {
                            state: state.clone(),
                        }),
                    })
                }
            })),
            ..Default::default()
        })
        .start(deps, last_unique_id)
        .await?;
    let component = quota.store(fixture).await?;
    let seed = quota
        .seed_agent(&component, agent_key!("DbKvCompletion", "completion-seed"))
        .await?;
    stop_when_idle(&seed, "seed idle teardown").await?;
    quota.limits.run_batch_for_test().await;

    let durable = mode == AgentMode::Durable;
    let name = if durable {
        agent_key!("DbKvCompletion", "completion-target")
    } else {
        agent_key!("EphemeralDbKvCompletion", "completion-target")
    };
    let key = IdempotencyKey::fresh();
    let method = match operation {
        Operation::Keyvalue => "set_twice",
        Operation::Execute => "execute_twice",
        Operation::Commit => "commit",
    };
    let target = quota
        .suspended_target(&seed, &component, &name, durable, &key, method)
        .await?;
    let input = if operation == Operation::Keyvalue {
        data_value!(format!("{}-completion", component.id))
    } else {
        data_value!(ADDRESS)
    };
    let invocation = AbortOnDropHandle::new(tokio::spawn({
        let executor = quota.executor.clone();
        let component = component.clone();
        let name = name.clone();
        let key = key.clone();
        let input = input.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(&component, &name, &key, method, input)
                .await
        }
    }));
    let mut scenario = CompletionStop {
        quota,
        state,
        operation,
        method,
        component,
        name,
        key,
        input,
        target,
        invocation,
        refreshes: Vec::new(),
    };
    let result = scenario.run().await;
    drop(release_providers);
    let CompletionStop {
        quota,
        target,
        invocation,
        refreshes,
        ..
    } = scenario;
    let refresh_cleanup = async {
        for refresh in refreshes {
            within(
                GATE_TIMEOUT,
                "test refresh cleanup did not settle after provider release",
                refresh,
            )
            .await??;
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if !invocation.is_finished() {
        invocation.abort();
        let _ = invocation.await;
    }
    drop((target, seed));
    drop(quota);
    match (result, refresh_cleanup) {
        (Err(error), Err(cleanup)) => {
            Err(error.context(format!("test cleanup also failed: {cleanup}")))
        }
        (Err(error), Ok(())) => Err(error),
        (Ok(()), cleanup) => cleanup,
    }
}

impl CompletionStop {
    async fn run(&mut self) -> anyhow::Result<()> {
        let start = self.stop_while_provider_pending().await?;
        let expected = self.release_and_check_stopped(start).await?;
        self.check_settled_accounting().await?;
        if self.target.durable() {
            self.recover_durable(start, expected).await
        } else {
            self.retry_ephemeral().await
        }
    }

    /// Holds the provider call pending, exhausts the memory quota and checks that the accepted
    /// stop keeps the provider work, the open Start and the accruing account interval. Returns
    /// the index of the provider call's Start.
    async fn stop_while_provider_pending(&mut self) -> anyhow::Result<OplogIndex> {
        let quota = &self.quota;
        let state = &self.state;
        let operation = self.operation;
        let worker = &self.target.worker;
        let owned = &self.target.owned;
        state.call.wait_pending().await?;
        let before = quota.executor.committed_oplog(owned).await?;
        ensure!(count_agent_invocation_pair_since(&before, OplogIndex::INITIAL) == (2, 1));
        let start = if operation == Operation::Commit {
            let entries = raw_history(worker).await?.entries;
            ensure!(
                !entries
                    .values()
                    .any(|e| matches!(e, OplogEntry::CommittedRemoteTransaction { .. }))
            );
            entries
                .values()
                .find_map(|e| match e {
                    OplogEntry::PreCommitRemoteTransaction { begin_index, .. } => {
                        Some(*begin_index)
                    }
                    _ => None,
                })
                .context("entered commit must follow committed pre-marker")?
        } else {
            let boundary = if operation == Operation::Keyvalue {
                "keyvalue::eventual::set"
            } else {
                "rdbms::postgres::db-connection::execute"
            };
            let starts: Vec<_> = before
                .starts_of(boundary)
                .into_iter()
                .map(|e| e.oplog_index)
                .collect();
            ensure!(
                starts.len() == 1,
                "expected one provider Start: {before:#?}"
            );
            starts[0]
        };
        ensure!(before.call(start).terminal_count() == 0);
        quota
            .limits
            .initialize_account(quota.context.account_id)
            .await?;
        let mut raw = worker.raw_interrupt_for_test();
        self.refreshes
            .push(AbortOnDropHandle::new(quota.exhaust().await?));
        let kind = within(GATE_TIMEOUT, "suspend signal", raw.recv()).await??;
        ensure!(matches!(kind, InterruptKind::Suspend(_)));
        let registry = &quota.registry;
        let baseline = registry.applied_updates().len();
        tokio::time::sleep(ACCRUAL_SETTLE).await;
        self.refreshes.push(AbortOnDropHandle::new(tokio::spawn({
            let limits = quota.limits.clone();
            async move { limits.run_batch_for_test().await }
        })));
        spin_until(
            GATE_TIMEOUT,
            "held account interval did not submit memory byte-time",
            move || async move {
                Ok(
                    if registry.applied_updates()[baseline..].iter().any(|u| {
                        u.memory_gb_seconds_delta > 0 || u.memory_byte_nanoseconds_remainder > 0
                    }) {
                        Ok(())
                    } else {
                        Err("no memory byte-time since the stop".to_string())
                    },
                )
            },
        )
        .await?;
        ensure!(
            state.call.state.load(Ordering::SeqCst) == PENDING,
            "accepted stop dropped or returned provider work"
        );
        ensure!(!self.invocation.is_finished() && worker.is_loaded().await);
        ensure!(
            registry.applied_updates()[baseline..]
                .iter()
                .any(|u| u.memory_gb_seconds_delta > 0 || u.memory_byte_nanoseconds_remainder > 0),
            "held account interval must keep accruing memory byte-time"
        );
        let held = quota.executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(
            held.call(start).terminal_count() == 0
                && count_agent_invocation_pair_since(&held, OplogIndex::INITIAL) == (2, 1)
        );
        OplogRules::of(&held)
            .count("Cancelled", Count::exactly(0), |entry| {
                matches!(entry, PublicOplogEntry::Cancelled(_))
            })
            .ensure()?;
        Ok(start)
    }

    /// Releases the provider and checks that the stop recorded its real End before the
    /// physical release, with no successor effect. Returns the provider effects so far.
    async fn release_and_check_stopped(
        &mut self,
        start: OplogIndex,
    ) -> anyhow::Result<Vec<String>> {
        let state = &self.state;
        let operation = self.operation;
        let worker = &self.target.worker;
        let owned = &self.target.owned;
        state.call.release.add_permits(1);
        if operation == Operation::Commit {
            state.cleanup.wait_pending().await?;
            ensure!(state.call.state.load(Ordering::SeqCst) == RETURNED);
            let entries = raw_history(worker).await?.entries;
            ensure!(entries.values().any(|e| matches!(e, OplogEntry::CommittedRemoteTransaction { begin_index, .. } if *begin_index == start)));
            ensure!(entries.values().filter(|e| matches!(e, OplogEntry::End { start_index, .. } if *start_index == start)).count() == 1);
            ensure!(!self.invocation.is_finished());
            ensure!(state.effects() == ["tx-statement", "pre-commit", "commit"]);
            state.cleanup.release.add_permits(1);
        }
        self.target
            .wait_unloaded("physical completion-only release")
            .await?;
        worker.join_accepted_stops_for_test().await?;
        worker.retained_cleanup_for_test().await?;
        ensure!(state.call.state.load(Ordering::SeqCst) == RETURNED);
        let stopped = self
            .quota
            .executor
            .get_oplog(owned, OplogIndex::INITIAL)
            .await?;
        ensure!(
            stopped.call(start).terminal_count() == 1,
            "provider completion must retain its real End: {stopped:#?}"
        );
        OplogRules::of(&stopped)
            .count("Cancelled", Count::exactly(0), |entry| {
                matches!(entry, PublicOplogEntry::Cancelled(_))
            })
            .ensure()?;
        let expected: Vec<String> = if operation == Operation::Commit {
            ["tx-statement", "pre-commit", "commit", "cleanup"]
                .into_iter()
                .map(str::to_string)
                .collect()
        } else {
            vec!["first".to_string()]
        };
        ensure!(
            state.effects() == expected,
            "post-completion successor ran before stop: effects={:?}, starts={:?}",
            state.effects(),
            state.starts()
        );
        ensure!(
            state.starts()
                == if operation == Operation::Commit {
                    vec!["tx-statement", "commit", "cleanup"]
                } else {
                    vec!["first"]
                }
        );
        let history = self.target.raw_history().await?;
        let errors = history.errors();
        if self.target.durable() {
            ensure!(errors.is_empty(), "{errors:?}");
            ensure!(!self.invocation.is_finished());
        } else {
            ensure_ephemeral_stop_error(Resource::Memory, &errors)?;
            ensure!(
                within(
                    GATE_TIMEOUT,
                    "ephemeral invocation failure",
                    &mut self.invocation
                )
                .await??
                .is_err()
            );
        }
        Ok(expected)
    }

    /// The held refreshes settle, the closed window stops accruing memory, and the start
    /// policy is restored.
    async fn check_settled_accounting(&mut self) -> anyhow::Result<()> {
        let quota = &self.quota;
        for refresh in self.refreshes.drain(..) {
            within(
                GATE_TIMEOUT,
                "Registry refresh did not settle after physical release",
                refresh,
            )
            .await??;
        }
        quota.limits.run_batch_for_test().await;
        let settled = quota.registry.applied_updates().len();
        tokio::time::sleep(ACCRUAL_SETTLE).await;
        quota.limits.run_batch_for_test().await;
        ensure!(quota.registry.applied_updates()[settled..].iter().all(|u| u.memory_gb_seconds_delta == 0 && u.memory_byte_nanoseconds_remainder == 0));
        quota.set_policy(quota.policy.clone()).await?.await?;
        Ok(())
    }

    /// The same-key reconstruction completes the invocation without repeating the completed
    /// provider effect, and a same-key lookup runs no provider work.
    async fn recover_durable(
        &mut self,
        start: OplogIndex,
        expected: Vec<String>,
    ) -> anyhow::Result<()> {
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let state = &self.state;
        executor.resume(owned, false).await?;
        within(
            GATE_TIMEOUT,
            "ordinary same-key reconstruction",
            &mut self.invocation,
        )
        .await???;
        let recovered = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(
            recovered.call(start).terminal_count() == 1
                && count_agent_invocation_pair_since(&recovered, OplogIndex::INITIAL) == (2, 2)
        );
        let after = state.effects();
        ensure!(
            after
                == if self.operation == Operation::Commit {
                    expected
                } else {
                    vec!["first".to_string(), "second".to_string()]
                },
            "completed history repeated a provider effect: {after:?}"
        );
        executor
            .invoke_and_await_agent_with_key(
                &self.component,
                &self.name,
                &self.key,
                self.method,
                self.input.clone(),
            )
            .await?;
        ensure!(
            state.effects() == after,
            "same-key lookup executed provider work"
        );
        Ok(())
    }

    /// A fresh ephemeral instance runs both provider effects.
    async fn retry_ephemeral(&mut self) -> anyhow::Result<()> {
        self.quota
            .executor
            .invoke_and_await_agent(
                &self.component,
                &agent_key!("EphemeralDbKvCompletion", "completion-probe"),
                self.method,
                self.input.clone(),
            )
            .await?;
        ensure!(self.state.effects() == ["first", "first", "second"]);
        Ok(())
    }
}
