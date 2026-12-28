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

//! The snapshot hooks of the `HookEffect` agent (host-api-tests): each agent's constructor names
//! the effect that its load hook makes against a counting test peer.

use super::peers::{TcpPeer, UdpPeer};
use super::{
    Fixture, assert_not_replayable, assert_stopped_for_good, assert_successes, incomplete_start,
    marked_update, settled_update_outcomes, snapshot_every_invocation, the_failure, tip,
    unmarked_update, wait_for_update_outcomes,
};
use crate::Tracing;
use anyhow::anyhow;
use futures::FutureExt;
use golem_common::model::card::{
    CardId, CardManagedByRuntimeDerived, StoredCard, parse_polymorphic_permission,
};
use golem_common::model::oplog::{PublicOplogEntry, PublicOplogEntryWithIndex, UpdateFailureClass};
use golem_common::model::{
    AgentId, NamedRetryPolicy, OplogIndex, OwnedAgentId, Predicate, PredicateValue, RdbmsPoolKey,
    RetryPolicy, TransactionId,
};
use golem_common::{agent_key, data_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_test_framework::components::rdb::docker_postgres::DockerPostgresRdb;
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor::services::card::{CardService, CardState, RuntimeCardCreation};
use golem_worker_executor::services::rdbms::ignite::IgniteType;
use golem_worker_executor::services::rdbms::mysql::MysqlType;
use golem_worker_executor::services::rdbms::postgres::PostgresType;
use golem_worker_executor::services::rdbms::{
    DbResult, DbResultStream, DbTransaction, Rdbms, RdbmsError, RdbmsService, RdbmsStatus,
    RdbmsTransactionStatus, RdbmsType,
};
use golem_worker_executor::storage::keyvalue::fault_injecting::KeyValueStorageFaults;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestCardService, TestContext, TestExecutorOverrides,
    TestWorkerExecutor, WorkerExecutorTestDependencies,
};
use pretty_assertions::assert_eq;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

const HOOK_EFFECT: &str = "HookEffect";

/// The WASM file of a newer revision of host-api-tests with the same code.
const SAME_CODE: &str = "golem_it_host_api_tests_release";

/// The overrides of the load-hook tests over `base`: a snapshot after every invocation, and
/// agent sockets.
fn hook_overrides(base: TestExecutorOverrides) -> TestExecutorOverrides {
    TestExecutorOverrides {
        configure: snapshot_every_invocation().configure,
        ..base
    }
    .with_agent_sockets()
}

/// A [`Fixture`] of host-api-tests with [`hook_overrides`]. `HookEffect` may derive cards, which
/// the `card` hook does and the tests' default card does not grant.
async fn hooks(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    base: TestExecutorOverrides,
) -> anyhow::Result<Fixture> {
    let context = TestContext::new(last_unique_id);
    let storage = KeyValueStorageFaults::default();
    let overrides = hook_overrides(base);
    let executor = Fixture::executor(deps, &context, &storage, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .grant(
            HOOK_EFFECT,
            [parse_polymorphic_permission("card(*) @ * : derive : *")?],
        )
        .store()
        .await?;
    Ok(Fixture {
        executor,
        context,
        component,
        storage,
        overrides,
    })
}

/// Starts `HookEffect(effect, port)`, runs `method` and waits for the snapshot after it.
async fn source(
    fixture: &Fixture,
    effect: &str,
    port: u16,
    method: &str,
) -> anyhow::Result<OwnedAgentId> {
    let agent = agent_key!(HOOK_EFFECT, effect.to_string(), port);
    let source_id = fixture
        .executor
        .start_agent(&fixture.component.id, agent.clone())
        .await?;
    let params = if method == "set" {
        data_value!(7u64)
    } else {
        data_value!()
    };
    fixture
        .executor
        .invoke_and_await_agent(&fixture.component, &agent, method, params)
        .await?;
    wait_for_snapshot_after_last_invocation(&fixture.executor, &source_id).await?;
    Ok(source_id)
}

/// Waits for the snapshot after the last `AgentInvocationFinished` of `source_id`.
async fn wait_for_snapshot_after_last_invocation(
    executor: &TestWorkerExecutor,
    source_id: &OwnedAgentId,
) -> anyhow::Result<OplogIndex> {
    let finished = executor
        .get_oplog(source_id, OplogIndex::INITIAL)
        .await?
        .iter()
        .rev()
        .find(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .map(|entry| entry.oplog_index)
        .ok_or_else(|| anyhow!("no invocation of {source_id} finished"))?;
    executor
        .wait_for_snapshot_after(
            source_id,
            finished,
            golem_test_framework::dsl::SETTLE_TIMEOUT,
        )
        .await
}

/// How many invocations the RPC peer `HookEffect("rpc-peer", port)` received; zero when the
/// peer was never created.
async fn rpc_peer_invocations(fixture: &Fixture, port: u16) -> anyhow::Result<usize> {
    let peer = fixture.executor.keyed_agent_id(
        fixture.component.environment_id,
        &agent_key!(HOOK_EFFECT, "rpc-peer".to_string(), port),
    )?;
    if fixture
        .executor
        .get_worker_metadata_opt(&peer)
        .await?
        .is_none()
    {
        return Ok(0);
    }
    Ok(fixture
        .executor
        .get_oplog(&peer, OplogIndex::INITIAL)
        .await?
        .iter()
        .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .count())
}

/// Asserts that the update of an unmarked fork failed because its load hook broke the read-only
/// rule.
fn assert_read_only_violation(outcome: &PublicOplogEntryWithIndex) {
    let rendered = format!("{outcome:?}").to_lowercase();
    assert!(
        rendered.contains("read-only") || rendered.contains("readonly"),
        "the load hook did not fail by the read-only rule: {outcome:?}"
    );
}

/// One load-hook effect: the method that prepares the source, and the boundary that the refusal
/// names, if it names one.
struct Effect {
    effect: &'static str,
    port: u16,
    method: &'static str,
    refused: Option<&'static str>,
}

/// Each `HookEffect` source takes a snapshot, and a never-live fork of it, cut after the snapshot
/// record, is updated to a newer revision with the same code. The record is the baseline, so the
/// load hook runs and makes its effect: an HTTP request, an RPC call, a promise creation or
/// completion, a card derivation, a P3 TCP connect, a P3 UDP send or a P3 UDP receive. Each update
/// is refused as not replayable, and no effect reaches its peer, the promise store or the card
/// service. Two sources, one with an HTTP and one with an RPC hook, first apply a manual update,
/// so their baseline is the promoted snapshot of that update. The controls: a fork whose hook
/// makes no effect replays, and unmarked forks of the HTTP, RPC and promise cuts fail by the
/// read-only rule and reach no peer and no promise either.
#[test]
#[timeout("6m")]
async fn the_effects_of_a_load_hook_of_a_never_live_fork_are_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let created_cards = Arc::new(AtomicUsize::new(0));
    let fixture = hooks(
        last_unique_id,
        deps,
        host_api_tests,
        TestExecutorOverrides {
            create_card_service: Some(Arc::new({
                let created = created_cards.clone();
                move || {
                    Arc::new(CountingCardService {
                        created: created.clone(),
                    })
                }
            })),
            ..Default::default()
        },
    )
    .await?;
    let executor = &fixture.executor;
    let tcp = TcpPeer::answering().await?;
    let promoted_peer = TcpPeer::answering().await?;
    let udp = UdpPeer::start().await?;
    let rpc_port = 40_001;
    let promoted_rpc_port = 40_002;
    let effects = [
        Effect {
            effect: "http",
            port: tcp.port,
            method: "set",
            refused: Some("http::client::send"),
        },
        Effect {
            effect: "rpc",
            port: rpc_port,
            method: "set",
            refused: Some("golem::rpc::wasm-rpc::upsert"),
        },
        Effect {
            effect: "create-promise",
            port: 0,
            method: "prepare_promise",
            refused: Some("promise"),
        },
        Effect {
            effect: "complete-promise",
            port: 0,
            method: "prepare_promise",
            refused: Some("promise"),
        },
        Effect {
            effect: "card",
            port: 0,
            method: "set",
            refused: Some("permissions"),
        },
        Effect {
            effect: "tcp",
            port: tcp.port,
            method: "set",
            refused: None,
        },
        Effect {
            effect: "udp",
            port: udp.port,
            method: "set",
            refused: None,
        },
        Effect {
            effect: "udp-receive",
            port: 0,
            method: "set",
            refused: None,
        },
    ];
    let mut sources = Vec::new();
    for effect in &effects {
        sources.push(source(&fixture, effect.effect, effect.port, effect.method).await?);
    }
    let promoted_sources = [
        source(&fixture, "http", promoted_peer.port, "set").await?,
        source(&fixture, "rpc", promoted_rpc_port, "set").await?,
    ];
    let harmless = source(&fixture, "none", tcp.port, "set").await?;
    let promoted = fixture.newer_revision(SAME_CODE).await?;
    let target = fixture.newer_revision(SAME_CODE).await?;
    // The manual update promotes the snapshot of each source to its baseline. The source saved
    // the snapshot itself, so its own load makes no effect.
    for promoted_source in &promoted_sources {
        executor
            .manual_update_worker(promoted_source, promoted, false)
            .await?;
        executor
            .wait_for_component_revision(promoted_source, promoted, Duration::from_secs(60))
            .await?;
    }

    let promises = (
        fixture.storage.calls("create"),
        fixture.storage.calls("complete"),
    );
    let cards = created_cards.load(Ordering::SeqCst);
    let mut failures = Vec::new();
    let cases = effects
        .iter()
        .map(|effect| (effect.effect, effect.refused))
        .chain([
            ("promoted http", Some("http::client::send")),
            ("promoted rpc", Some("golem::rpc::wasm-rpc::upsert")),
        ]);
    for ((effect, refused), source_id) in cases.zip(sources.iter().chain(&promoted_sources)) {
        let checked = async {
            let cut = tip(executor, source_id).await?;
            let (fork, outcomes) = marked_update(executor, source_id, cut, target).await?;
            let failed = the_failure(&outcomes)?;
            assert_not_replayable(failed, refused);
            // The promoted baseline is the snapshot of a `SuccessfulUpdate`, not a periodic
            // snapshot record, so only the other updates are snapshot-assisted.
            if !effect.starts_with("promoted") {
                assert!(failed.snapshot_assisted_details.is_some(), "{failed:?}");
            }
            // A refused update stops the fork for good.
            assert_stopped_for_good(executor, &fork, 1).await
        };
        if let Err(error) = std::panic::AssertUnwindSafe(checked)
            .catch_unwind()
            .await
            .unwrap_or_else(|panic| Err(anyhow!("{}", panic_message(&panic))))
        {
            failures.push(format!("{effect}: {error:#}"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");

    let cut = tip(executor, &harmless).await?;
    let (_, outcomes) = marked_update(executor, &harmless, cut, target).await?;
    assert_successes(&outcomes, 1);
    let PublicOplogEntry::SuccessfulUpdate(succeeded) = &outcomes[0].entry else {
        unreachable!()
    };
    assert!(
        succeeded.snapshot_assisted_details.is_some(),
        "{succeeded:?}"
    );

    // The unmarked controls of the HTTP, RPC, create-promise and complete-promise sources.
    for source_id in &sources[..4] {
        assert_read_only_violation(
            &unmarked_update(executor, source_id, tip(executor, source_id).await?, target).await?,
        );
    }

    assert_eq!(tcp.connections().await?, 0);
    assert_eq!(promoted_peer.connections().await?, 0);
    assert_eq!(udp.datagrams().await?, 0);
    assert_eq!(rpc_peer_invocations(&fixture, rpc_port).await?, 0);
    assert_eq!(rpc_peer_invocations(&fixture, promoted_rpc_port).await?, 0);
    assert_eq!(
        (
            fixture.storage.calls("create"),
            fixture.storage.calls("complete")
        ),
        promises
    );
    assert_eq!(created_cards.load(Ordering::SeqCst), cards);
    Ok(())
}

fn panic_message(panic: &Box<dyn std::any::Any + Send>) -> String {
    panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|text| text.to_string()))
        .unwrap_or_else(|| "a panic".to_string())
}

/// The test card service, counting the runtime cards it is asked to create.
struct CountingCardService {
    created: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl CardService for CountingCardService {
    async fn record_revoked_cards(&self, card_ids: &[CardId]) {
        TestCardService.record_revoked_cards(card_ids).await
    }

    async fn check_cards(
        &self,
        card_ids: Vec<CardId>,
    ) -> Result<HashMap<CardId, CardState>, WorkerExecutorError> {
        TestCardService.check_cards(card_ids).await
    }

    async fn create_runtime_card(
        &self,
        card: StoredCard,
        provenance: CardManagedByRuntimeDerived,
    ) -> Result<RuntimeCardCreation, WorkerExecutorError> {
        self.created.fetch_add(1, Ordering::SeqCst);
        TestCardService.create_runtime_card(card, provenance).await
    }
}

/// An HTTP request left incomplete by a real executor restart. A never-live fork cut after
/// its `Start`, updated to its own revision, sends nothing, appends no `End`, and writes one
/// `SuccessfulUpdate`. The control, an unmarked fork of the same cut, sends the request again.
#[test]
#[timeout("4m")]
async fn an_incomplete_http_request_of_a_never_live_fork_is_never_sent_again(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = hooks(last_unique_id, deps, host_api_tests, Default::default()).await?;
    let peer = TcpPeer::silent().await?;
    let agent = agent_key!(HOOK_EFFECT, "none".to_string(), peer.port);
    let source_id = fixture
        .executor
        .start_agent(&fixture.component.id, agent.clone())
        .await?;
    fixture
        .executor
        .invoke_agent(&fixture.component, &agent, "call_http", data_value!())
        .await?;
    peer.wait_for(1).await?;
    let cut = incomplete_start(&fixture.executor, &source_id, OplogIndex::NONE).await?;
    let fixture = fixture.restarted(deps).await?;
    // The source repairs its own incomplete request after the restart.
    peer.wait_for(2).await?;

    let (_, outcomes) = marked_update(
        &fixture.executor,
        &source_id,
        cut,
        fixture.component.revision,
    )
    .await?;
    assert_successes(&outcomes, 1);
    assert_eq!(peer.connections().await?, 2);

    fixture.executor.fork_worker(&source_id, cut).await?;
    peer.wait_for(3).await?;
    Ok(())
}

/// The same for an incomplete RPC call: the never-live fork writes one `SuccessfulUpdate` and
/// calls no peer.
#[test]
#[timeout("4m")]
async fn an_incomplete_rpc_call_of_a_never_live_fork_replays_and_calls_no_peer(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = hooks(last_unique_id, deps, host_api_tests, Default::default()).await?;
    let port = 40_009;
    let agent = agent_key!(HOOK_EFFECT, "none".to_string(), port);
    let source_id = fixture
        .executor
        .start_agent(&fixture.component.id, agent.clone())
        .await?;
    fixture
        .executor
        .invoke_agent(&fixture.component, &agent, "call_rpc_wait", data_value!())
        .await?;
    wait_for_rpc_peer_invocations(&fixture, port, 1).await?;
    let cut = incomplete_start(&fixture.executor, &source_id, OplogIndex::NONE).await?;
    let fixture = fixture.restarted(deps).await?;
    // The source repairs its own incomplete call after the restart, which reaches the peer
    // again; the fork starts only after that.
    wait_for_rpc_peer_invocations(&fixture, port, 2).await?;
    let peer_invocations = rpc_peer_invocations(&fixture, port).await?;

    let (_, outcomes) = marked_update(
        &fixture.executor,
        &source_id,
        cut,
        fixture.component.revision,
    )
    .await?;
    assert_successes(&outcomes, 1);
    assert_eq!(
        rpc_peer_invocations(&fixture, port).await?,
        peer_invocations
    );
    Ok(())
}

async fn wait_for_rpc_peer_invocations(
    fixture: &Fixture,
    port: u16,
    count: usize,
) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(30), async {
        while rpc_peer_invocations(fixture, port).await? < count {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        anyhow::Ok(())
    })
    .await?
}

/// The database of the tests that commit a transaction, with the table their agents write to. The
/// tests share it and run in parallel, and concurrent `CREATE TABLE IF NOT EXISTS` statements can
/// fail in Postgres, so the table is created here.
#[test_r::test_dep(scope = Shared)]
async fn never_live_postgres() -> DockerPostgresRdb {
    let postgres = DockerPostgresRdb::new(&uuid::Uuid::new_v4().to_string(), false).await;
    let pool = sqlx::PgPool::connect(&postgres.public_connection_string())
        .await
        .expect("the database accepts connections");
    sqlx::query("CREATE TABLE completion_effects (label TEXT)")
        .execute(&pool)
        .await
        .expect("the table is created");
    postgres
}

/// Every call that reaches the PostgreSQL service, by operation and agent. A call here is an
/// attempt to reach the database.
#[derive(Clone, Default)]
struct DatabaseCalls {
    calls: Arc<std::sync::Mutex<Vec<(&'static str, AgentId)>>>,
    failing_status: Arc<std::sync::Mutex<Vec<AgentId>>>,
}

impl DatabaseCalls {
    fn record(&self, operation: &'static str, agent_id: &AgentId) {
        self.calls.lock().unwrap().push((operation, *agent_id));
    }

    fn count(&self, operation: Option<&str>, agent_id: &AgentId) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(op, agent)| agent == agent_id && operation.is_none_or(|wanted| *op == wanted))
            .count()
    }

    fn total(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    /// The status query of `agent_id` fails with an error that the executor does not retry.
    fn fail_status_of(&self, agent_id: &AgentId) {
        self.failing_status.lock().unwrap().push(*agent_id);
    }

    fn overrides(&self) -> TestExecutorOverrides {
        let calls = self.clone();
        TestExecutorOverrides {
            wrap_rdbms_service: Some(Arc::new(move |inner| {
                Arc::new(CountingRdbms {
                    postgres: Arc::new(CountingPostgres {
                        inner: inner.postgres(),
                        calls: calls.clone(),
                    }),
                    inner,
                })
            })),
            ..Default::default()
        }
    }
}

struct CountingRdbms {
    inner: Arc<dyn RdbmsService>,
    postgres: Arc<CountingPostgres>,
}

impl RdbmsService for CountingRdbms {
    fn ignite(&self) -> Arc<dyn Rdbms<IgniteType>> {
        self.inner.ignite()
    }
    fn mysql(&self) -> Arc<dyn Rdbms<MysqlType>> {
        self.inner.mysql()
    }
    fn postgres(&self) -> Arc<dyn Rdbms<PostgresType>> {
        self.postgres.clone()
    }
}

struct CountingPostgres {
    inner: Arc<dyn Rdbms<PostgresType>>,
    calls: DatabaseCalls,
}

type PgValue = <PostgresType as RdbmsType>::DbValue;

#[async_trait::async_trait]
impl Rdbms<PostgresType> for CountingPostgres {
    async fn create(&self, address: &str, agent_id: &AgentId) -> Result<RdbmsPoolKey, RdbmsError> {
        self.calls.record("create", agent_id);
        self.inner.create(address, agent_id).await
    }
    async fn exists(&self, key: &RdbmsPoolKey, agent_id: &AgentId) -> bool {
        self.inner.exists(key, agent_id).await
    }
    async fn remove(&self, key: &RdbmsPoolKey, agent_id: &AgentId) -> bool {
        self.inner.remove(key, agent_id).await
    }
    async fn execute(
        &self,
        key: &RdbmsPoolKey,
        agent_id: &AgentId,
        statement: &str,
        params: Vec<PgValue>,
    ) -> Result<u64, RdbmsError> {
        self.calls.record("execute", agent_id);
        self.inner.execute(key, agent_id, statement, params).await
    }
    async fn query_stream(
        &self,
        key: &RdbmsPoolKey,
        agent_id: &AgentId,
        statement: &str,
        params: Vec<PgValue>,
    ) -> Result<Arc<dyn DbResultStream<PostgresType> + Send + Sync>, RdbmsError> {
        self.calls.record("query_stream", agent_id);
        self.inner
            .query_stream(key, agent_id, statement, params)
            .await
    }
    async fn query(
        &self,
        key: &RdbmsPoolKey,
        agent_id: &AgentId,
        statement: &str,
        params: Vec<PgValue>,
    ) -> Result<DbResult<PostgresType>, RdbmsError> {
        self.calls.record("query", agent_id);
        self.inner.query(key, agent_id, statement, params).await
    }
    async fn begin_transaction(
        &self,
        key: &RdbmsPoolKey,
        agent_id: &AgentId,
    ) -> Result<Arc<dyn DbTransaction<PostgresType> + Send + Sync>, RdbmsError> {
        self.calls.record("begin", agent_id);
        self.inner.begin_transaction(key, agent_id).await
    }
    async fn get_transaction_status(
        &self,
        key: &RdbmsPoolKey,
        agent_id: &AgentId,
        transaction_id: &TransactionId,
    ) -> Result<RdbmsTransactionStatus, RdbmsError> {
        self.calls.record("status", agent_id);
        if self.calls.failing_status.lock().unwrap().contains(agent_id) {
            return Err(RdbmsError::Other("the status query fails".to_string()));
        }
        self.inner
            .get_transaction_status(key, agent_id, transaction_id)
            .await
    }
    async fn cleanup_transaction(
        &self,
        key: &RdbmsPoolKey,
        agent_id: &AgentId,
        transaction_id: &TransactionId,
    ) -> Result<(), RdbmsError> {
        self.calls.record("cleanup", agent_id);
        self.inner
            .cleanup_transaction(key, agent_id, transaction_id)
            .await
    }
    async fn status(&self) -> RdbmsStatus {
        self.inner.status().await
    }
}

fn postgres_port(postgres: &DockerPostgresRdb) -> anyhow::Result<u16> {
    let address = postgres.public_connection_string();
    let (_, rest) = address
        .rsplit_once(':')
        .ok_or_else(|| anyhow!("no port in {address}"))?;
    let (port, _) = rest
        .split_once('/')
        .ok_or_else(|| anyhow!("no database in {address}"))?;
    Ok(port.parse()?)
}

/// A load hook that opens a PostgreSQL connection and begins a transaction. On a
/// never-live fork the transaction scope is refused: the database service gets no call, and the
/// update fails as `NotReplayable`. The control, an unmarked twin of the same cut, begins the transaction at
/// the database.
#[test]
#[timeout("5m")]
async fn a_never_live_load_hook_begins_no_database_transaction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    never_live_postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let calls = DatabaseCalls::default();
    let fixture = hooks(last_unique_id, deps, host_api_tests, calls.overrides()).await?;
    let port = postgres_port(never_live_postgres)?;
    let source_id = source(&fixture, "rdbms-begin", port, "set").await?;
    let cut = tip(&fixture.executor, &source_id).await?;
    let target = fixture.newer_revision(SAME_CODE).await?;

    let (_, outcomes) = marked_update(&fixture.executor, &source_id, cut, target).await?;
    let failed = the_failure(&outcomes)?;
    assert!(failed.snapshot_assisted_details.is_some(), "{failed:?}");
    assert_not_replayable(failed, Some("<scope:transaction>"));
    assert_eq!(calls.total(), 0);

    let twin = unmarked_update(&fixture.executor, &source_id, cut, target).await?;
    assert!(
        calls
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|(op, _)| *op == "begin"),
        "the unmarked load hook did not begin its transaction: {twin:?}"
    );
    Ok(())
}

/// The index of the one entry of `agent_id` that `matches` selects.
async fn the_entry(
    executor: &TestWorkerExecutor,
    agent_id: &OwnedAgentId,
    matches: impl Fn(&PublicOplogEntry) -> bool,
) -> anyhow::Result<OplogIndex> {
    let oplog = executor.get_oplog(agent_id, OplogIndex::INITIAL).await?;
    let mut found = oplog.iter().filter(|entry| matches(&entry.entry));
    let entry = found
        .next()
        .ok_or_else(|| anyhow!("no matching entry in {oplog:?}"))?;
    assert!(found.next().is_none(), "{oplog:?}");
    Ok(entry.oplog_index)
}

/// Overrides whose RDBMS service counts every call in `calls`, and whose retry policy gives a
/// failed transaction status query up at once.
fn database_overrides(calls: &DatabaseCalls) -> TestExecutorOverrides {
    TestExecutorOverrides {
        retry_policies: Some(vec![
            NamedRetryPolicy {
                name: "status-give-up".to_string(),
                priority: 100,
                predicate: Predicate::PropEq {
                    property: "verb".to_string(),
                    value: PredicateValue::Text("transaction-status".to_string()),
                },
                policy: RetryPolicy::Never,
            },
            NamedRetryPolicy {
                name: "permissive-trap".to_string(),
                priority: 0,
                predicate: Predicate::True,
                policy: RetryPolicy::CountBox {
                    max_retries: 5,
                    inner: Box::new(RetryPolicy::Periodic(Duration::from_millis(1))),
                },
            },
        ]),
        ..calls.overrides()
    }
}

/// The load-hook fixture with [`database_overrides`].
async fn database_hooks(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    calls: &DatabaseCalls,
) -> anyhow::Result<Fixture> {
    hooks(
        last_unique_id,
        deps,
        host_api_tests,
        database_overrides(calls),
    )
    .await
}

/// A source that committed a PostgreSQL transaction at the database and is held before it
/// records the commit: its oplog ends with the `PreCommitRemoteTransaction` marker. A fork
/// cannot cut between the marker and a recorded terminal, so the forks of the marker cut are made
/// while the source is held.
struct HeldCommit {
    source_id: OwnedAgentId,
    pre_commit: OplogIndex,
    held: golem_worker_executor_test_utils::AgentInitializationEnqueueGateHandle,
    commit: tokio::task::JoinHandle<anyhow::Result<golem_test_framework::dsl::AgentResult>>,
}

impl HeldCommit {
    /// Starts `agent_type`, invokes `touch` first when `touch` is set and waits for the snapshot
    /// after it, then commits a transaction and holds the source at the marker.
    async fn start(
        fixture: &Fixture,
        postgres: &DockerPostgresRdb,
        agent_type: &'static str,
        touch: bool,
    ) -> anyhow::Result<Self> {
        let address = postgres.public_connection_string();
        let name = format!("never-live-rdbms-{}", uuid::Uuid::new_v4());
        let source = agent_key!(agent_type, name.clone());
        let source_id = fixture
            .executor
            .start_agent(&fixture.component.id, source.clone())
            .await?;
        if touch {
            fixture
                .executor
                .invoke_and_await_agent(&fixture.component, &source, "touch", data_value!())
                .await?;
            wait_for_snapshot_after_last_invocation(&fixture.executor, &source_id).await?;
        }
        let mut held = fixture
            .executor
            .gate_next_remote_transaction_terminal_append(&source_id.agent_id)
            .await;
        let commit = {
            let executor = fixture.executor.clone();
            let component = fixture.component.clone();
            tokio::spawn(async move {
                executor
                    .invoke_and_await_agent(&component, &source, "commit", data_value!(address))
                    .await
            })
        };
        tokio::time::timeout(Duration::from_secs(60), held.entered()).await?;
        let pre_commit = the_entry(&fixture.executor, &source_id, |entry| {
            matches!(entry, PublicOplogEntry::PreCommitRemoteTransaction(_))
        })
        .await?;
        assert_eq!(tip(&fixture.executor, &source_id).await?, pre_commit);
        Ok(Self {
            source_id,
            pre_commit,
            held,
            commit,
        })
    }

    /// Lets the source record its commit and returns its tip after the commit.
    async fn finish(self, fixture: &Fixture) -> anyhow::Result<OplogIndex> {
        drop(self.held);
        self.commit.await??;
        tip(&fixture.executor, &self.source_id).await
    }
}

/// A source commits a PostgreSQL transaction.
///
/// - A never-live fork cut at the `PreCommitRemoteTransaction` marker, which has no terminal,
///   updated to its own revision: the database service gets no call, the fork appends no
///   transaction terminal, and the update succeeds.
/// - A never-live fork of the completed transaction replays it with no database call.
/// - Control: an unmarked fork of the same marker cut resolves the incomplete terminal with one
///   status query and records the commit. The unmarked fork whose status query fails
///   permanently is in the next test.
#[test]
#[timeout("6m")]
async fn a_marked_fork_replays_a_postgres_commit_without_reaching_the_database(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    never_live_postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let calls = DatabaseCalls::default();
    let fixture = database_hooks(last_unique_id, deps, host_api_tests, &calls).await?;
    let source = HeldCommit::start(&fixture, never_live_postgres, "DbKvCompletion", false).await?;
    let source_id = source.source_id.clone();
    let pre_commit = source.pre_commit;
    let marked_at_marker = fixture
        .executor
        .fork_worker_never_live(&source_id, pre_commit)
        .await?;
    let twin = fixture.executor.fork_worker(&source_id, pre_commit).await?;
    let completed = source.finish(&fixture).await?;
    let marked_completed = fixture
        .executor
        .fork_worker_never_live(&source_id, completed)
        .await?;

    for (fork, cut) in [
        (marked_at_marker, pre_commit),
        (marked_completed, completed),
    ] {
        fixture
            .executor
            .auto_update_worker(&fork, fixture.component.revision, false)
            .await?;
        let outcomes = settled_update_outcomes(&fixture.executor, &fork, cut).await?;
        assert_eq!(outcomes.len(), 1, "{cut}: {outcomes:?}");
        assert!(
            matches!(outcomes[0].entry, PublicOplogEntry::SuccessfulUpdate(_)),
            "{cut}: {outcomes:?}"
        );
        let oplog = fixture
            .executor
            .get_oplog(&fork, OplogIndex::INITIAL)
            .await?;
        // The fork writes its own `StreamSession` record at a cut inside an invocation, and the
        // update its `PendingUpdate` entries. Nothing else: no transaction terminal and no call.
        let appended = super::entry_kinds(&oplog, cut);
        assert!(
            appended.iter().all(|kind| matches!(
                kind.as_str(),
                "StreamSession" | "PendingUpdate" | "SuccessfulUpdate"
            )),
            "{cut}: {appended:?}"
        );
        assert_eq!(calls.count(None, &fork.agent_id), 0, "{cut}");
    }

    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let oplog = fixture
                .executor
                .get_oplog(&twin, OplogIndex::INITIAL)
                .await?;
            if oplog.iter().any(|entry| {
                entry.oplog_index > pre_commit
                    && matches!(entry.entry, PublicOplogEntry::CommittedRemoteTransaction(_))
            }) {
                break anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;
    assert_eq!(calls.count(Some("status"), &twin.agent_id), 1);
    Ok(())
}

/// A classified permanent host failure, on the control of the previous test: an unmarked fork
/// cut at a `PreCommitRemoteTransaction` marker with no terminal, whose transaction status query
/// fails permanently, updated to a newer revision. The update writes one `FailedUpdate` of class
/// `Operational`, in a full replay (`DbKvCompletion`) and in a snapshot-assisted replay whose
/// transaction lies after the snapshot (`SnapshotDbCommit`). A never-live fork makes no status
/// query, so this case is unmarked.
#[test]
#[timeout("6m")]
async fn a_permanently_failing_transaction_status_query_fails_an_update_as_operational(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    never_live_postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let calls = DatabaseCalls::default();
    let fixture = database_hooks(last_unique_id, deps, host_api_tests, &calls).await?;
    let mut failing = Vec::new();
    for (agent_type, assisted) in [("DbKvCompletion", false), ("SnapshotDbCommit", true)] {
        let source = HeldCommit::start(&fixture, never_live_postgres, agent_type, assisted).await?;
        // The status query of an unmarked fork runs as soon as the fork starts, so its ID is
        // chosen, and its status query made to fail, before the fork.
        let target = AgentId::random(
            source
                .source_id
                .agent_id
                .type_id()
                .ok_or_else(|| anyhow!("{} has no agent type", source.source_id))?,
        );
        calls.fail_status_of(&target);
        let fork = fixture
            .executor
            .fork_worker_to(&source.source_id, &target, source.pre_commit)
            .await?;
        let pre_commit = source.pre_commit;
        source.finish(&fixture).await?;
        failing.push((agent_type, assisted, fork, pre_commit));
    }
    // An unmarked fork starts at once. Its own start fails at the status query, and a start
    // without a pending update reads that failure after a snapshot as a snapshot divergence: it
    // rejects the snapshot records for the incarnation. A real restart ends the incarnation, and
    // the failed fork does not start again, so the update's start is the first one that may
    // select a record.
    for (agent_type, _, fork, pre_commit) in &failing {
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let oplog = fixture
                    .executor
                    .get_oplog(fork, OplogIndex::INITIAL)
                    .await?;
                if oplog.iter().any(|entry| {
                    entry.oplog_index > *pre_commit
                        && matches!(entry.entry, PublicOplogEntry::Error(_))
                }) {
                    break anyhow::Ok(());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await?
        .map_err(|error| anyhow!("{agent_type}: {error}"))?;
    }
    let fixture = fixture.restarted(deps).await?;
    let newer = fixture.newer_revision(SAME_CODE).await?;
    for (agent_type, assisted, fork, pre_commit) in failing {
        fixture
            .executor
            .auto_update_worker(&fork, newer, false)
            .await?;
        let outcome = wait_for_update_outcomes(&fixture.executor, &fork, pre_commit, 1, false)
            .await?
            .remove(0);
        let PublicOplogEntry::FailedUpdate(failed) = &outcome.entry else {
            return Err(anyhow!(
                "{agent_type}: the update did not fail: {outcome:?}"
            ));
        };
        assert_eq!(
            failed.failure_class,
            UpdateFailureClass::Operational,
            "{agent_type}: {failed:?}"
        );
        assert_eq!(
            failed.snapshot_assisted_details.is_some(),
            assisted,
            "{agent_type}: {failed:?}"
        );
        assert!(
            calls.count(Some("status"), &fork.agent_id) >= 1,
            "{agent_type}"
        );
    }
    Ok(())
}
