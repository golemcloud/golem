use super::*;
use golem_common::model::InterruptKind;
use golem_common::model::Timestamp;
use golem_common::model::agent::AgentMode;
use golem_common::model::oplog::{AgentError, OplogEntry};
use golem_test_framework::dsl::{GATE_TIMEOUT, spin_until, within};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::oplog::OplogService;
use golem_worker_executor::services::{HasOplogService, UsesAllDeps};
use golem_worker_executor::workerctx::default::Context as WorkerContext;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use test_r::test;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::TryRecvError;
use tokio::sync::oneshot;

const METHOD: &str = "tcp_collect_p3";
const RECEIVE_CHUNK: &str = "sockets::types::tcp-socket::receive-chunk";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FirstStop {
    Deletion,
    Quota,
    User,
}

macro_rules! stop_order_test {
    ($name:ident, $first:expr, $durable:expr) => {
        #[test]
        #[timeout("2m")]
        async fn $name(
            last_unique_id: &LastUniqueId,
            deps: &WorkerExecutorTestDependencies,
            #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
            _tracing: &Tracing,
        ) -> anyhow::Result<()> {
            stop_order(last_unique_id, deps, host_api_tests, $first, $durable).await
        }
    };
}

stop_order_test!(
    deletion_claim_rejects_later_quota_stop_durable,
    FirstStop::Deletion,
    true
);
stop_order_test!(
    deletion_claim_rejects_later_quota_stop_ephemeral,
    FirstStop::Deletion,
    false
);
stop_order_test!(
    quota_stop_survives_later_deletion_durable,
    FirstStop::Quota,
    true
);
stop_order_test!(
    quota_stop_survives_later_deletion_ephemeral,
    FirstStop::Quota,
    false
);
stop_order_test!(
    user_stop_rejects_later_quota_stop_durable,
    FirstStop::User,
    true
);
stop_order_test!(
    user_stop_rejects_later_quota_stop_ephemeral,
    FirstStop::User,
    false
);

async fn stop_order(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    first: FirstStop,
    durable: bool,
) -> anyhow::Result<()> {
    let mut scenario =
        StopOrder::start(last_unique_id, deps, host_api_tests, first, durable).await?;
    let mut race = scenario.race_stops().await?;
    let entries = scenario.retire(&mut race).await?;
    scenario.shutdown.cancel();
    scenario.check_history(&entries, &race);
    Ok(())
}

/// A TCP receive that is open in its invocation while a deletion, a quota stop or a user stop
/// arrives first and another stop follows.
struct StopOrder {
    original_prefix: BTreeMap<OplogIndex, OplogEntry>,
    original_last: OplogIndex,
    source: Arc<dyn OplogService>,
    mode: AgentMode,
    stored_key: InvocationId,
    worker: Arc<Worker<WorkerContext>>,
    socket: TcpStream,
    invocation: JoinHandle<anyhow::Result<AgentResult>>,
    _listener: TcpListener,
    owned: OwnedAgentId,
    id: AgentId,
    executor: TestWorkerExecutor,
    context: TestContext,
    limits: Arc<ResourceLimitsGrpc>,
    shutdown: CancellationToken,
    registry: Arc<MutableResourceLimitsRegistry>,
    policy: MonthlyResourcePolicy,
    first: FirstStop,
    durable: bool,
}

/// The state after both stops: the first one's cause, receipts and the held deletion.
struct Race {
    cause: InterruptKind,
    user: InterruptKind,
    raw: broadcast::Receiver<InterruptKind>,
    receipt: broadcast::Receiver<()>,
    deleting: Option<JoinHandle<anyhow::Result<()>>>,
    before_remove: Option<(oneshot::Receiver<()>, oneshot::Sender<()>)>,
    refresh: JoinHandle<()>,
}

impl StopOrder {
    /// Starts the executor and the invocation, and waits until its TCP receive is open.
    async fn start(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        host_api_tests: &PrecompiledComponent,
        first: FirstStop,
        durable: bool,
    ) -> anyhow::Result<Self> {
        let policy = available_quota_policy();
        let registry = Arc::new(MutableResourceLimitsRegistry::new(policy.clone()));
        let shutdown = CancellationToken::new();
        let metering = ResourceUsageMeteringConfig {
            compute: false,
            memory: true,
            filesystem: false,
        };
        let limits = ResourceLimitsGrpc::new(
            registry.clone(),
            UNBOUNDED_BATCH_INTERVAL,
            Duration::ZERO,
            metering,
            shutdown.clone(),
        );
        let context = TestContext::new(last_unique_id);
        let executor = start_with_resource_limits_and_configure(
            deps,
            &context,
            limits.clone(),
            Arc::new(move |config| {
                config.agent_sockets.enabled = true;
                config.resource_usage_metering = metering;
            }),
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, host_api_tests)
            .store()
            .await?;
        let name = if durable {
            agent_key!("Networking", format!("stop-order-{first:?}"))
        } else {
            agent_key!("EphemeralNetworking", format!("stop-order-{first:?}"))
        };
        let key = IdempotencyKey::fresh();
        let id = if durable {
            executor
                .start_agent(&component.id, name.clone())
                .await?
                .agent_id
        } else {
            invocation_agent_id(
                &executor,
                component.environment_id,
                &name,
                false,
                &key,
                METHOD,
            )
        };
        let owned = OwnedAgentId::new(context.default_environment_id, &id);
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let invocation = tokio::spawn({
            let key = key.clone();
            let executor = executor.clone();
            async move {
                executor
                    .invoke_and_await_agent_with_key(
                        &component,
                        &name,
                        &key,
                        METHOD,
                        data_value!(port),
                    )
                    .await
            }
        });
        let (socket, _) = within(
            GATE_TIMEOUT,
            "the guest's TCP connection",
            listener.accept(),
        )
        .await??;
        let worker = executor
            .production_active_agent(&owned)
            .await
            .unwrap()
            .primary();
        {
            let (executor, owned) = (&executor, &owned);
            spin_until(GATE_TIMEOUT, "the open TCP receive", move || async move {
                let entries = executor.committed_oplog(owned).await?;
                if let Some(start) = entries.first_index_of(|entry| {
                    matches!(entry, PublicOplogEntry::Start(start) if start.function_name == RECEIVE_CHUNK)
                }) {
                    assert!(!entries.iter().any(|entry| match &entry.entry {
                        PublicOplogEntry::End(end) => end.start_index == start,
                        PublicOplogEntry::Cancelled(cancelled) => cancelled.start_index == start,
                        _ => false,
                    }));
                    return Ok(Ok(()));
                }
                Ok(Err("no TCP receive Start".to_string()))
            })
            .await?;
        }
        let stored_key = executor.external_invocation_key(&id, &key, METHOD).await?;
        let mode = if durable {
            AgentMode::Durable
        } else {
            AgentMode::Ephemeral
        };
        let source = worker.all().oplog_service();
        let original_last = source.get_last_index(&owned, mode, None).await?;
        let original_prefix = source
            .read_exact(
                &owned,
                mode,
                OplogIndex::INITIAL,
                original_last.as_u64(),
                None,
            )
            .await?;
        assert!(
            !original_prefix.is_empty(),
            "the committed invocation prefix must be present in its actual storage mode"
        );
        Ok(Self {
            original_prefix,
            original_last,
            source,
            mode,
            stored_key,
            worker,
            socket,
            invocation,
            _listener: listener,
            owned,
            id,
            executor,
            context,
            limits,
            shutdown,
            registry,
            policy,
            first,
            durable,
        })
    }

    fn delete(&self) -> JoinHandle<anyhow::Result<()>> {
        tokio::spawn({
            let executor = self.executor.clone();
            let owned = self.owned.clone();
            async move { executor.delete_worker(&owned).await }
        })
    }

    /// Applies the first stop and then the second while the terminal append is held, releases
    /// the append, and joins the accepted stops.
    async fn race_stops(&self) -> anyhow::Result<Race> {
        let first = self.first;
        let worker = &self.worker;
        let mut raw = worker.raw_interrupt_for_test();
        let helper = worker.await_interrupt_for_test();
        let (mut selected, release_outcome) = self
            .executor
            .gate_next_invocation_outcome_append(&self.id)
            .await;
        let mut deleting = None;
        let mut before_remove = (first != FirstStop::User)
            .then(|| self.executor.gate_next_oplog_delete(&self.owned, self.mode));
        if first == FirstStop::Deletion {
            deleting = Some(self.delete());
            // Hold the actual terminal write after deletion fences execution. The separate
            // monthly_running_owner_guard tests cover Deleting before any interrupt exists.
            within(
                GATE_TIMEOUT,
                "deletion selected its terminal before the quota update",
                &mut selected,
            )
            .await??;
        }
        let user = InterruptKind::Interrupt(Timestamp::now_utc());
        if first == FirstStop::User {
            worker
                .set_interrupting(user)
                .await?
                .expect("accepted user stop");
        }
        let mode = self.mode;
        let capacity = || {
            worker
                .owner_runtime_resources()
                .with_monthly_capacity(mode, |capacity| capacity)
        };
        let initial = capacity();
        self.limits
            .initialize_account(self.context.account_id)
            .await?;
        let mut updates = self
            .limits
            .subscribe_capacity_updates_for_test(self.context.account_id)
            .await?;
        drop(updates.borrow_and_update());
        let mut exhausted = self.policy.clone();
        exhausted.available_memory_gb_seconds = 0;
        self.registry.set_policy(exhausted);
        let refresh =
            applied_refresh(&self.limits, &self.registry, self.context.account_id).await?;
        within(
            GATE_TIMEOUT,
            "the exhausted capacity update",
            updates.changed(),
        )
        .await??;
        let applied = capacity();
        assert_eq!(
            applied.exhaustion.map(|value| value.reason()),
            Some("monthly memory exhausted")
        );
        assert_eq!(applied.policy_revision, initial.policy_revision + 1);
        assert_eq!(applied.period, initial.period);
        assert_eq!(applied.fuel_generation, initial.fuel_generation);
        drop(updates);
        if first == FirstStop::Quota {
            within(
                GATE_TIMEOUT,
                "quota selected before deletion",
                &mut selected,
            )
            .await??;
        }
        if first == FirstStop::Quota {
            deleting = Some(self.delete());
        }
        if first == FirstStop::User {
            within(
                GATE_TIMEOUT,
                "selected first-stop terminal append",
                selected,
            )
            .await??;
        }
        let mut receipt = published_interrupt_receipt(worker.as_ref()).await?;
        assert!(matches!(receipt.try_recv(), Err(TryRecvError::Empty)));
        release_outcome.send(false).unwrap();
        within(GATE_TIMEOUT, "stop receipt", receipt.recv()).await??;
        let cause = within(GATE_TIMEOUT, "raw interrupt", raw.recv()).await??;
        assert_eq!(
            within(GATE_TIMEOUT, "helper interrupt", helper).await?,
            cause
        );
        within(
            GATE_TIMEOUT,
            "join accepted stops",
            worker.join_accepted_stops_for_test(),
        )
        .await??;
        if first != FirstStop::User {
            within(
                GATE_TIMEOUT,
                "actual oplog-service delete before storage changes",
                &mut before_remove.as_mut().unwrap().0,
            )
            .await??;
        }
        Ok(Race {
            cause,
            user,
            raw,
            receipt,
            deleting,
            before_remove,
            refresh,
        })
    }

    /// Waits until the stopped worker closed its connection and unloaded, checks its stored
    /// prefix, finishes the deletion and the invocation, and returns the stopped history.
    async fn retire(
        &mut self,
        race: &mut Race,
    ) -> anyhow::Result<BTreeMap<OplogIndex, OplogEntry>> {
        let worker = self.worker.as_ref();
        let mut byte = [0];
        assert!(matches!(
            within(
                GATE_TIMEOUT,
                "the stopped guest's TCP connection to close",
                self.socket.read(&mut byte),
            )
            .await?,
            Ok(0) | Err(_)
        ));
        wait_unloaded(worker, "the stopped worker to unload").await?;
        worker.retained_cleanup_for_test().await?;
        // Deletion has closed the resident oplog by this storage boundary. Read its actual
        // mode through the service; the user-only case keeps its original resident read below.
        let last = self
            .source
            .get_last_index(&self.owned, self.mode, None)
            .await?;
        let stored = self
            .source
            .read_exact(
                &self.owned,
                self.mode,
                OplogIndex::INITIAL,
                last.as_u64(),
                None,
            )
            .await?;
        assert!(stored.len() >= self.original_prefix.len());
        assert_eq!(
            stored
                .range(..=self.original_last)
                .map(|(index, entry)| (*index, entry.clone()))
                .collect::<BTreeMap<_, _>>(),
            self.original_prefix
        );
        let entries = if self.first == FirstStop::User {
            raw_history(worker).await?.entries
        } else {
            stored
        };
        assert!(
            !entries
                .values()
                .any(|entry| matches!(entry, OplogEntry::Revert { .. }))
        );
        if let Some(deleting) = race.deleting.take() {
            race.before_remove.take().unwrap().1.send(()).unwrap();
            within(GATE_TIMEOUT, "the deletion", deleting).await???;
            assert!(
                !self
                    .source
                    .try_exists(&self.owned, self.mode, None)
                    .await
                    .map_err(anyhow::Error::msg)?
            );
        }
        (&mut race.refresh).await?;
        assert!(matches!(
            race.receipt.try_recv(),
            Err(TryRecvError::Empty | TryRecvError::Closed)
        ));
        assert!(matches!(
            race.raw.try_recv(),
            Err(TryRecvError::Empty | TryRecvError::Closed)
        ));
        assert!(
            within(
                GATE_TIMEOUT,
                "the stopped invocation's result",
                &mut self.invocation
            )
            .await??
            .is_err()
        );
        Ok(entries)
    }

    /// Checks which stop owns the terminal of the stopped history.
    fn check_history(&self, entries: &BTreeMap<OplogIndex, OplogEntry>, race: &Race) {
        let (cause, user) = (race.cause, race.user);
        assert_eq!(stored_key_starts(entries, &self.stored_key).len(), 1);
        assert_eq!(
            entries
                .values()
                .filter(|e| matches!(e, OplogEntry::AgentInvocationStarted { .. }))
                .count(),
            2
        );
        assert_eq!(
            entries
                .values()
                .filter(|e| matches!(e, OplogEntry::AgentInvocationFinished { .. }))
                .count(),
            1
        );
        let errors: Vec<_> = entries
            .values()
            .filter_map(|e| match e {
                OplogEntry::Error { error, .. } => Some(error),
                _ => None,
            })
            .collect();
        let suspends = entries
            .values()
            .filter(|e| matches!(e, OplogEntry::Suspend { .. }))
            .count();
        let interrupts = entries
            .values()
            .filter(|e| matches!(e, OplogEntry::Interrupted { .. }))
            .count();
        if self.first == FirstStop::Quota {
            assert!(matches!(cause, InterruptKind::Suspend(_)));
            assert_eq!(suspends, usize::from(self.durable));
            if self.durable {
                let lifecycle: Vec<_> = entries
                    .values()
                    .filter(|entry| {
                        matches!(
                            entry,
                            OplogEntry::Suspend { .. } | OplogEntry::Interrupted { .. }
                        )
                    })
                    .collect();
                // Deletion can establish its own stop after the quota outcome was claimed.
                assert!(matches!(
                    lifecycle.as_slice(),
                    [OplogEntry::Suspend { .. }]
                        | [OplogEntry::Suspend { .. }, OplogEntry::Interrupted { .. }]
                ));
                assert!(errors.is_empty(), "{errors:?}");
            } else {
                assert_eq!(interrupts, 0);
                assert!(
                    matches!(errors.as_slice(), [AgentError::EphemeralCannotSuspend(_)]),
                    "{errors:?}"
                );
            }
        } else {
            assert!(matches!(cause, InterruptKind::Interrupt(_)));
            if self.first == FirstStop::User {
                assert_eq!(cause, user);
            }
            assert_eq!(interrupts, 1);
            assert_eq!(suspends, 0);
            assert!(errors.is_empty(), "{errors:?}");
        }
    }
}
