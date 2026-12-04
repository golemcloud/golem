// A caller that suspends while it waits on another agent's invocation registers with that
// agent, which records the registration in its oplog, and the agent wakes it when the
// invocation has a result. Every test but the lost wake and the repeated registrations sets the
// wake fallback to minutes, and every test but the one whose registration does not answer also the
// poll interval, so only a wake resumes the caller within `WOKEN_WITHIN`.
// Covered: an awaited call; handle awaits by the starter and by a manager; a schedule; a long
// wait; a lost wake; a failed wake; a registration that does not answer; failed and cancelled
// outcomes; waiters that no longer wait; a restart between the registration and the terminal; an
// interrupt of the target; one registration per waiter; a fork of the target.

use super::guest_invocation_handles::{HandleAnswer, RpcCallOutcome, ends_of, started, starts_of};
use super::*;
use golem_worker_executor_test_utils::{WakeRecording, WakeRecordingRpc};
use pretty_assertions::assert_eq;
use std::time::{SystemTime, UNIX_EPOCH};
use test_r::test;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_rpc_rust")]
    PrecompiledComponent
);

const SUSPEND_AFTER: Duration = Duration::from_secs(2);
const SUSPENDED_WITHIN: Duration = Duration::from_secs(30);
const WOKEN_WITHIN: Duration = Duration::from_secs(15);
const NEVER: Duration = Duration::from_secs(300);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
const BLOCKED_METHOD: &str = "inc_after_promise";
const AWAITED_CALL: &str = "golem::rpc::wasm-rpc::invoke_and_await";

/// The wakes the executor sends, and switches that drop or fail them or hold the registrations.
#[derive(Clone, Default)]
struct Wakes(WakeRecording);

impl Wakes {
    /// The wakes whose send started. A waiter resumes only after its wake's send started, so
    /// the count is exact once the waiter's result arrived.
    fn sent(&self) -> usize {
        self.0.sent.load(Ordering::SeqCst)
    }

    /// The wakes whose send returned. A local wake has decided whether to activate its waiter
    /// by the time its send returns.
    fn returned(&self) -> usize {
        self.0.returned.load(Ordering::SeqCst)
    }

    fn overrides(&self, poll_after: Duration, fallback: Duration) -> TestExecutorOverrides {
        let recording = self.0.clone();
        TestExecutorOverrides {
            configure: Some(Arc::new(move |config| {
                config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
                config.suspend.rpc_suspend_after = SUSPEND_AFTER;
                config.suspend.rpc_poll_after = poll_after;
                config.suspend.rpc_wake_fallback_after = fallback;
            })),
            wrap_rpc: Some(Arc::new(move |rpc| {
                Arc::new(WakeRecordingRpc::new(rpc, recording.clone()))
            })),
            ..Default::default()
        }
    }

    /// Waits until more than `before` wake sends returned.
    async fn returned_after(&self, before: usize) -> anyhow::Result<()> {
        tokio::time::timeout(WOKEN_WITHIN, async {
            while self.returned() <= before {
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("no wake was sent"))
    }
}

struct Fixture {
    executor: TestWorkerExecutor,
    component: ComponentDto,
    overrides: TestExecutorOverrides,
}

impl Fixture {
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
        fixture: &PrecompiledComponent,
        overrides: TestExecutorOverrides,
    ) -> anyhow::Result<Self> {
        let executor = start_with_overrides(deps, context, overrides.clone()).await?;
        Self::with_executor(executor, context, fixture, overrides).await
    }

    /// As [`Self::start`], with an executor whose fork activation stays local.
    async fn start_with_local_resume(
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
        fixture: &PrecompiledComponent,
        overrides: TestExecutorOverrides,
    ) -> anyhow::Result<Self> {
        let executor =
            crate::fork::start_with_local_resume_and(deps, context, overrides.clone()).await?;
        Self::with_executor(executor, context, fixture, overrides).await
    }

    async fn with_executor(
        executor: TestWorkerExecutor,
        context: &TestContext,
        fixture: &PrecompiledComponent,
        overrides: TestExecutorOverrides,
    ) -> anyhow::Result<Self> {
        let component = executor
            .component_dep(&context.default_environment_id, fixture)
            .store()
            .await?;
        Ok(Self {
            executor,
            component,
            overrides,
        })
    }

    async fn restart(
        self,
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
    ) -> anyhow::Result<Self> {
        let Self {
            executor,
            component,
            overrides,
        } = self;
        drop(executor);
        let executor = start_with_overrides(deps, context, overrides.clone()).await?;
        Ok(Self {
            executor,
            component,
            overrides,
        })
    }

    async fn call<T: FromSchema>(
        &self,
        agent: &ParsedAgentKey,
        method: &str,
        input: TypedSchemaValue,
    ) -> anyhow::Result<T> {
        self.executor
            .invoke_and_await_agent(&self.component, agent, method, input)
            .await?
            .into_typed::<T>()
    }

    async fn start_agent(&self, agent: &ParsedAgentKey) -> anyhow::Result<OwnedAgentId> {
        self.executor
            .start_agent(&self.component.id, agent.clone())
            .await
    }

    /// Starts a blocking counter and returns it with the promise that gates its
    /// `inc_after_promise`.
    async fn counter(&self, name: &str) -> anyhow::Result<(OwnedAgentId, PromiseId)> {
        let counter = agent_key!("RpcBlockingCounter", name);
        let owned = self.start_agent(&counter).await?;
        let promise = self.call(&counter, "create_promise", data_value!()).await?;
        Ok((owned, promise))
    }

    async fn complete(&self, promise: &PromiseId) -> anyhow::Result<()> {
        self.executor
            .complete_promise(
                &self.executor.context.default_environment_id,
                promise,
                vec![],
            )
            .await?;
        Ok(())
    }

    fn spawn(
        &self,
        agent: &ParsedAgentKey,
        key: &IdempotencyKey,
        method: &'static str,
        input: TypedSchemaValue,
    ) -> tokio::task::JoinHandle<anyhow::Result<AgentResult>> {
        let executor = self.executor.clone();
        let component = self.component.clone();
        let agent = agent.clone();
        let key = key.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent_with_key(&component, &agent, &key, method, input)
                .await
        })
    }

    async fn suspended(&self, agent: &OwnedAgentId) -> anyhow::Result<()> {
        self.executor
            .wait_for_status(agent, AgentStatus::Suspended, SUSPENDED_WITHIN)
            .await?;
        Ok(())
    }

    /// Waits until the agent's oplog holds `count` `Suspend` entries.
    async fn suspensions(&self, agent: &OwnedAgentId, count: usize) -> anyhow::Result<()> {
        tokio::time::timeout(SUSPENDED_WITHIN, async {
            loop {
                let suspends = self
                    .oplog(agent)
                    .await?
                    .iter()
                    .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Suspend(_)))
                    .count();
                if suspends >= count {
                    return Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("the agent did not suspend {count} times"))?
    }

    async fn status(&self, agent: &OwnedAgentId) -> anyhow::Result<AgentStatus> {
        Ok(self.executor.get_worker_metadata(agent).await?.status)
    }

    fn loads(&self, agent: &OwnedAgentId) -> usize {
        self.executor.instance_load_count(&agent.agent_id)
    }

    async fn oplog(&self, agent: &OwnedAgentId) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        self.executor.get_oplog(agent, OplogIndex::INITIAL).await
    }

    /// The waiters that the agent's oplog records as registered, and the number of
    /// `RpcWaitersWoken` entries in it.
    async fn waiter_entries(&self, agent: &OwnedAgentId) -> anyhow::Result<(Vec<AgentId>, usize)> {
        let oplog = self.oplog(agent).await?;
        let registered = oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::RpcWaiterRegistered(params) => Some(params.waiter_agent_id),
                _ => None,
            })
            .collect();
        let woken = oplog
            .iter()
            .filter(|entry| matches!(&entry.entry, PublicOplogEntry::RpcWaitersWoken(_)))
            .count();
        Ok((registered, woken))
    }

    /// Waits until the agent's oplog holds a `RpcWaitersWoken` entry. The target records the
    /// wake after it was sent.
    async fn wake_recorded(&self, agent: &OwnedAgentId) -> anyhow::Result<()> {
        tokio::time::timeout(WOKEN_WITHIN, async {
            while self.waiter_entries(agent).await?.1 == 0 {
                tokio::time::sleep(POLL_INTERVAL).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .map_err(|_| anyhow::anyhow!("the target did not record the wake"))?
    }

    /// The number of `inc_after_promise` invocations the counter started.
    async fn target_runs(&self, counter: &OwnedAgentId) -> anyhow::Result<usize> {
        Ok(started(&self.oplog(counter).await?, BLOCKED_METHOD).len())
    }
}

/// The result of a waiting invocation, which a wake must deliver within `WOKEN_WITHIN`.
async fn woken<T: FromSchema>(
    waiting: tokio::task::JoinHandle<anyhow::Result<AgentResult>>,
    within: Duration,
) -> anyhow::Result<T> {
    tokio::time::timeout(within, waiting)
        .await
        .map_err(|_| anyhow::anyhow!("the waiting caller was not woken"))???
        .into_typed::<T>()
}

/// The `(seconds, nanoseconds)` of the wall-clock time `after` from now, and that time.
fn due_in(after: Duration) -> (u64, u32, SystemTime) {
    let due = SystemTime::now() + after;
    let since_epoch = due.duration_since(UNIX_EPOCH).unwrap();
    (since_epoch.as_secs(), since_epoch.subsec_nanos(), due)
}

/// An awaited call that suspends is resumed by its target's result, once, with a single
/// target invocation, and the caller loads only once more.
#[test]
#[timeout("3 minutes")]
async fn awaited_call_is_woken_by_the_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let wakes = Wakes::default();
    let f = Fixture::start(deps, &context, fixture, wakes.overrides(NEVER, NEVER)).await?;
    let (counter, promise) = f.counter("wake-awaited-counter").await?;
    let caller_key = agent_key!("CancelTester", "wake-awaited-caller");
    let caller = f.start_agent(&caller_key).await?;
    let waiting = f.spawn(
        &caller_key,
        &IdempotencyKey::fresh(),
        "await_counter",
        data_value!("wake-awaited-counter", promise.clone()),
    );
    f.suspended(&caller).await?;
    let loads = f.loads(&caller);

    f.complete(&promise).await?;
    let value: u64 = woken(waiting, WOKEN_WITHIN).await?;

    assert_eq!(value, 7);
    assert_eq!(wakes.sent(), 1, "the target wakes its one waiter once");
    assert_eq!(
        f.loads(&caller),
        loads + 1,
        "the wake loads the caller once"
    );
    assert_eq!(f.target_runs(&counter).await?, 1);
    Ok(())
}

/// A handle `await` after a `trigger` is woken both for the agent that started the invocation
/// and for a manager that only holds its ID.
#[test]
#[timeout("3 minutes")]
async fn handle_awaits_of_the_starter_and_of_a_manager_are_woken(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let wakes = Wakes::default();
    let f = Fixture::start(deps, &context, fixture, wakes.overrides(NEVER, NEVER)).await?;
    let (counter, promise) = f.counter("wake-handle-counter").await?;
    let starter_key = agent_key!("HandleProbe", "wake-handle-starter");
    let manager_key = agent_key!("HandleProbe", "wake-handle-manager");
    let starter = f.start_agent(&starter_key).await?;
    let manager = f.start_agent(&manager_key).await?;
    let id: String = f
        .call(
            &starter_key,
            "trigger_blocked",
            data_value!("wake-handle-counter", promise.clone()),
        )
        .await?;
    let starter_waiting = f.spawn(
        &starter_key,
        &IdempotencyKey::fresh(),
        "await_value",
        data_value!(id.clone()),
    );
    let manager_waiting = f.spawn(
        &manager_key,
        &IdempotencyKey::fresh(),
        "await_value",
        data_value!(id),
    );
    f.suspended(&starter).await?;
    f.suspended(&manager).await?;

    f.complete(&promise).await?;
    let starter_answer: HandleAnswer = woken(starter_waiting, WOKEN_WITHIN).await?;
    let manager_answer: HandleAnswer = woken(manager_waiting, WOKEN_WITHIN).await?;

    assert_eq!(starter_answer, HandleAnswer::Value { value: 7 });
    assert_eq!(
        manager_answer,
        HandleAnswer::Value { value: 7 },
        "a manager that did not start the invocation is woken too"
    );
    assert_eq!(wakes.sent(), 2, "each registered waiter is woken once");
    assert_eq!(f.target_runs(&counter).await?, 1);
    Ok(())
}

/// A handle `await` on a schedule is woken by the result of the scheduled invocation, not by
/// its deadline: past the deadline, while the scheduled invocation waits on its promise, the
/// waiter stays suspended.
#[test]
#[timeout("3 minutes")]
async fn handle_await_on_a_schedule_is_woken_by_the_scheduled_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let wakes = Wakes::default();
    let f = Fixture::start(deps, &context, fixture, wakes.overrides(NEVER, NEVER)).await?;
    let (counter, promise) = f.counter("wake-schedule-counter").await?;
    let probe_key = agent_key!("HandleProbe", "wake-schedule-probe");
    let probe = f.start_agent(&probe_key).await?;
    let (seconds, nanoseconds, due) = due_in(Duration::from_secs(6));
    let id: String = f
        .call(
            &probe_key,
            "schedule_blocked",
            data_value!(
                "wake-schedule-counter",
                promise.clone(),
                seconds,
                nanoseconds
            ),
        )
        .await?;
    let waiting = f.spawn(
        &probe_key,
        &IdempotencyKey::fresh(),
        "await_value",
        data_value!(id),
    );
    f.suspended(&probe).await?;
    let loads = f.loads(&probe);

    tokio::time::timeout(SUSPENDED_WITHIN, async {
        while f.target_runs(&counter).await? == 0 {
            tokio::time::sleep(POLL_INTERVAL).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .map_err(|_| anyhow::anyhow!("the scheduled invocation did not start"))??;
    assert!(SystemTime::now() >= due);
    assert_eq!(
        f.status(&probe).await?,
        AgentStatus::Suspended,
        "the waiter sleeps until the scheduled invocation finishes"
    );
    assert_eq!(wakes.sent(), 0, "the deadline wakes nobody");
    assert_eq!(f.loads(&probe), loads);

    f.complete(&promise).await?;
    let answer: HandleAnswer = woken(waiting, WOKEN_WITHIN).await?;

    assert_eq!(answer, HandleAnswer::Value { value: 7 });
    assert_eq!(wakes.sent(), 1);
    assert_eq!(
        f.loads(&probe),
        loads + 1,
        "only the result wakes the waiter"
    );
    assert_eq!(f.target_runs(&counter).await?, 1);
    Ok(())
}

/// A registered waiter does not poll: while the target works for 20 seconds with a 2-second
/// poll interval, the caller is not loaded again, and the result loads it once.
#[test]
#[timeout("3 minutes")]
async fn a_long_wait_does_not_reload_the_caller(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let wakes = Wakes::default();
    let f = Fixture::start(
        deps,
        &context,
        fixture,
        wakes.overrides(Duration::from_secs(2), NEVER),
    )
    .await?;
    let (_, promise) = f.counter("wake-long-counter").await?;
    let caller_key = agent_key!("CancelTester", "wake-long-caller");
    let caller = f.start_agent(&caller_key).await?;
    let waiting = f.spawn(
        &caller_key,
        &IdempotencyKey::fresh(),
        "await_counter",
        data_value!("wake-long-counter", promise.clone()),
    );
    f.suspended(&caller).await?;
    let loads = f.loads(&caller);

    tokio::time::sleep(Duration::from_secs(20)).await;
    assert_eq!(f.loads(&caller), loads, "a registered waiter does not poll");
    assert_eq!(f.status(&caller).await?, AgentStatus::Suspended);

    f.complete(&promise).await?;
    let value: u64 = woken(waiting, WOKEN_WITHIN).await?;

    assert_eq!(value, 7);
    assert_eq!(f.loads(&caller), loads + 1);
    Ok(())
}

/// A wake lost on its way to the waiter delays it only until its fallback timer, which then
/// resumes it with the result.
#[test]
#[timeout("3 minutes")]
async fn a_lost_wake_falls_back_to_the_timer(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let wakes = Wakes::default();
    wakes.0.drop_wakes.store(true, Ordering::SeqCst);
    let fallback = Duration::from_secs(10);
    let f = Fixture::start(deps, &context, fixture, wakes.overrides(NEVER, fallback)).await?;
    let (counter, promise) = f.counter("wake-lost-counter").await?;
    let caller_key = agent_key!("CancelTester", "wake-lost-caller");
    let caller = f.start_agent(&caller_key).await?;
    let waiting = f.spawn(
        &caller_key,
        &IdempotencyKey::fresh(),
        "await_counter",
        data_value!("wake-lost-counter", promise.clone()),
    );
    f.suspended(&caller).await?;
    let suspended_at = std::time::Instant::now();

    f.complete(&promise).await?;
    wakes.returned_after(0).await?;
    assert_eq!(
        f.status(&caller).await?,
        AgentStatus::Suspended,
        "nothing but the dropped wake resumes the caller before its fallback"
    );
    let value: u64 = woken(waiting, fallback + WOKEN_WITHIN).await?;

    assert_eq!(value, 7);
    // The test sees the suspension only after it was committed, so the fallback ends a little
    // sooner than measured from here; the margin covers that.
    assert!(
        suspended_at.elapsed() >= fallback - Duration::from_secs(1),
        "the caller resumes at its fallback, not earlier: {:?}",
        suspended_at.elapsed()
    );
    assert_eq!(f.target_runs(&counter).await?, 1);
    Ok(())
}

/// A wake that fails on its way to the waiter is retried, so the waiter resumes long before its
/// fallback timer.
#[test]
#[timeout("3 minutes")]
async fn a_failed_wake_is_retried(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let wakes = Wakes::default();
    wakes.0.fail_wakes.store(2, Ordering::SeqCst);
    let f = Fixture::start(deps, &context, fixture, wakes.overrides(NEVER, NEVER)).await?;
    let (counter, promise) = f.counter("wake-failed-counter").await?;
    let caller_key = agent_key!("CancelTester", "wake-failed-caller");
    let caller = f.start_agent(&caller_key).await?;
    let waiting = f.spawn(
        &caller_key,
        &IdempotencyKey::fresh(),
        "await_counter",
        data_value!("wake-failed-counter", promise.clone()),
    );
    f.suspended(&caller).await?;

    f.complete(&promise).await?;
    let value: u64 = woken(waiting, WOKEN_WITHIN).await?;

    assert_eq!(value, 7);
    assert_eq!(
        wakes.sent(),
        3,
        "two failed attempts, then the wake that reaches the waiter"
    );
    assert_eq!(f.target_runs(&counter).await?, 1);
    Ok(())
}

/// A registration that its target does not answer does not keep the caller resident: the
/// caller suspends and polls, and the poll returns the result.
#[test]
#[timeout("3 minutes")]
async fn an_unanswered_registration_does_not_hold_off_the_suspension(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let wakes = Wakes::default();
    wakes.0.hang_registrations.store(true, Ordering::SeqCst);
    let poll_after = Duration::from_secs(5);
    let f = Fixture::start(deps, &context, fixture, wakes.overrides(poll_after, NEVER)).await?;
    let (counter, promise) = f.counter("wake-hang-counter").await?;
    let caller_key = agent_key!("CancelTester", "wake-hang-caller");
    let caller = f.start_agent(&caller_key).await?;
    let waiting = f.spawn(
        &caller_key,
        &IdempotencyKey::fresh(),
        "await_counter",
        data_value!("wake-hang-counter", promise.clone()),
    );

    f.suspended(&caller).await?;
    f.complete(&promise).await?;
    let value: u64 = woken(waiting, poll_after + WOKEN_WITHIN).await?;

    assert_eq!(value, 7);
    assert_eq!(
        wakes.sent(),
        0,
        "no registration answered, so nobody is woken"
    );
    assert_eq!(f.target_runs(&counter).await?, 1);
    Ok(())
}

/// The waiter of a pending invocation that is cancelled is woken with the cancellation.
#[test]
#[timeout("3 minutes")]
async fn a_cancelled_invocation_wakes_its_waiter(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let wakes = Wakes::default();
    let f = Fixture::start(deps, &context, fixture, wakes.overrides(NEVER, NEVER)).await?;
    let (_, promise) = f.counter("wake-cancel-counter").await?;
    let starter_key = agent_key!("HandleProbe", "wake-cancel-starter");
    let manager_key = agent_key!("HandleProbe", "wake-cancel-manager");
    f.start_agent(&starter_key).await?;
    let manager = f.start_agent(&manager_key).await?;
    let _: String = f
        .call(
            &starter_key,
            "trigger_blocked",
            data_value!("wake-cancel-counter", promise.clone()),
        )
        .await?;
    let queued: String = f
        .call(
            &starter_key,
            "trigger_inc_by",
            data_value!("wake-cancel-counter", 1u64),
        )
        .await?;
    let waiting = f.spawn(
        &manager_key,
        &IdempotencyKey::fresh(),
        "await_unit",
        data_value!(queued.clone()),
    );
    f.suspended(&manager).await?;

    let cancelled: HandleAnswer = f.call(&starter_key, "cancel", data_value!(queued)).await?;
    assert_eq!(cancelled, HandleAnswer::Cancel { withdrawn: true });
    let answer: HandleAnswer = woken(waiting, WOKEN_WITHIN).await?;

    assert!(
        matches!(
            answer,
            HandleAnswer::Error {
                error: RpcCallOutcome::Cancelled { .. }
            }
        ),
        "{answer:?}"
    );
    assert_eq!(wakes.sent(), 1);
    f.complete(&promise).await?;
    Ok(())
}

/// The waiter of an invocation that fails is woken with the failure. The failing invocation
/// waits behind an RPC caller that suspends itself, so it fails only after that caller is
/// woken in turn.
#[test]
#[timeout("4 minutes")]
async fn a_failed_invocation_wakes_its_waiter(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let wakes = Wakes::default();
    let f = Fixture::start(deps, &context, fixture, wakes.overrides(NEVER, NEVER)).await?;
    let (_, promise) = f.counter("wake-fail-counter").await?;
    let tester_key = agent_key!("CancelTester", "wake-fail-tester");
    let probe_key = agent_key!("HandleProbe", "wake-fail-probe");
    let tester = f.start_agent(&tester_key).await?;
    let probe = f.start_agent(&probe_key).await?;
    let blocking = f.spawn(
        &tester_key,
        &IdempotencyKey::fresh(),
        "await_counter",
        data_value!("wake-fail-counter", promise.clone()),
    );
    f.suspended(&tester).await?;
    let failing: String = f
        .call(
            &probe_key,
            "trigger_failing",
            data_value!("wake-fail-tester", "wake-fail-counter"),
        )
        .await?;
    let waiting = f.spawn(
        &probe_key,
        &IdempotencyKey::fresh(),
        "await_unit",
        data_value!(failing),
    );
    f.suspended(&probe).await?;

    f.complete(&promise).await?;
    let value: u64 = woken(blocking, WOKEN_WITHIN).await?;
    assert_eq!(value, 7);
    // The failure takes the retry policy's attempts before it is final.
    let answer: HandleAnswer = woken(waiting, Duration::from_secs(60)).await?;

    assert!(
        matches!(
            answer,
            HandleAnswer::Error {
                error: RpcCallOutcome::RemoteInternalError { .. }
            }
        ),
        "{answer:?}"
    );
    assert_eq!(
        wakes.sent(),
        2,
        "the tester and the probe are each woken once"
    );
    Ok(())
}

/// A wake reaches only the registered incarnation while it waits: an interrupted waiter stays
/// interrupted and unloaded, a deleted waiter is not created again, and a recreated waiter that
/// is idle stays idle and unloaded.
#[test]
#[timeout("4 minutes")]
async fn a_wake_leaves_waiters_that_no_longer_wait_alone(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let wakes = Wakes::default();
    let f = Fixture::start(deps, &context, fixture, wakes.overrides(NEVER, NEVER)).await?;

    let mut cases = Vec::new();
    for case in ["interrupted", "deleted", "recreated"] {
        let counter_name = format!("wake-gone-{case}-counter");
        let (_, promise) = f.counter(&counter_name).await?;
        let caller_key = agent_key!("CancelTester", format!("wake-gone-{case}-caller"));
        let caller = f.start_agent(&caller_key).await?;
        let waiting = f.spawn(
            &caller_key,
            &IdempotencyKey::fresh(),
            "await_counter",
            data_value!(counter_name, promise.clone()),
        );
        f.suspended(&caller).await?;
        cases.push((case, caller_key, caller, promise, waiting));
    }

    for (case, caller_key, caller, promise, waiting) in cases {
        match case {
            "interrupted" => {
                f.executor.interrupt(&caller).await?;
                f.executor
                    .wait_for_status(&caller, AgentStatus::Interrupted, WOKEN_WITHIN)
                    .await?;
            }
            "deleted" => f.executor.delete_worker(&caller).await?,
            _ => {
                f.executor.delete_worker(&caller).await?;
                f.start_agent(&caller_key).await?;
                f.executor
                    .wait_for_status(&caller, AgentStatus::Idle, WOKEN_WITHIN)
                    .await?;
            }
        }
        let _ = tokio::time::timeout(WOKEN_WITHIN, waiting).await;
        let loads = f.loads(&caller);
        let returned = wakes.returned();

        f.complete(&promise).await?;
        wakes.returned_after(returned).await?;

        match case {
            "interrupted" => assert_eq!(f.status(&caller).await?, AgentStatus::Interrupted),
            "deleted" => assert!(
                f.executor.get_worker_metadata_opt(&caller).await?.is_none(),
                "a wake does not create a deleted waiter again"
            ),
            _ => assert_eq!(f.status(&caller).await?, AgentStatus::Idle),
        }
        assert_eq!(f.loads(&caller), loads, "the {case} waiter is not loaded");
    }
    Ok(())
}

/// The registration is durable: after a restart of the executor between the registration and
/// the target's terminal, the target still wakes the caller, and the caller's replay reads the
/// one recorded call.
#[test]
#[timeout("4 minutes")]
async fn a_restart_between_registration_and_terminal_keeps_the_wake(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let wakes = Wakes::default();
    let f = Fixture::start(deps, &context, fixture, wakes.overrides(NEVER, NEVER)).await?;
    let (counter, promise) = f.counter("wake-restart-counter").await?;
    let caller_key = agent_key!("CancelTester", "wake-restart-caller");
    let caller = f.start_agent(&caller_key).await?;
    let key = IdempotencyKey::fresh();
    let input = data_value!("wake-restart-counter", promise.clone());
    let waiting = f.spawn(&caller_key, &key, "await_counter", input.clone());
    f.suspended(&caller).await?;
    waiting.abort();
    assert_eq!(
        f.waiter_entries(&counter).await?,
        (vec![caller.agent_id], 0),
        "the target's oplog holds the registration before the restart"
    );

    let f = f.restart(deps, &context).await?;
    assert_eq!(f.status(&caller).await?, AgentStatus::Suspended);
    assert_eq!(f.loads(&caller), 0, "the restart does not load the caller");
    f.complete(&promise).await?;
    f.executor
        .wait_for_status(&caller, AgentStatus::Idle, WOKEN_WITHIN)
        .await
        .map_err(|_| anyhow::anyhow!("the restarted target did not wake the caller"))?;
    assert_eq!(
        f.loads(&caller),
        1,
        "only the wake loads the caller after the restart"
    );
    let value: u64 = f
        .executor
        .invoke_and_await_agent_with_key(&f.component, &caller_key, &key, "await_counter", input)
        .await?
        .into_typed()?;

    assert_eq!(value, 7);
    assert_eq!(wakes.sent(), 1);
    assert_eq!(f.target_runs(&counter).await?, 1);
    f.wake_recorded(&counter).await?;
    assert_eq!(
        f.waiter_entries(&counter).await?,
        (vec![caller.agent_id], 1)
    );
    let caller_oplog = f.oplog(&caller).await?;
    let calls = starts_of(&caller_oplog, AWAITED_CALL);
    assert_eq!(calls.len(), 1, "the caller records the call once");
    assert_eq!(ends_of(&caller_oplog, calls[0]), 1);
    Ok(())
}

/// An interrupt of the target publishes a completion that is not the result: it wakes nobody,
/// and the registration stays for the result of the resumed target, which wakes the caller once.
#[test]
#[timeout("3 minutes")]
async fn an_interrupt_of_the_target_wakes_nobody_and_the_result_does(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let wakes = Wakes::default();
    let f = Fixture::start(deps, &context, fixture, wakes.overrides(NEVER, NEVER)).await?;
    let (counter, promise) = f.counter("wake-interrupt-counter").await?;
    let caller_key = agent_key!("CancelTester", "wake-interrupt-caller");
    let caller = f.start_agent(&caller_key).await?;
    let waiting = f.spawn(
        &caller_key,
        &IdempotencyKey::fresh(),
        "await_counter",
        data_value!("wake-interrupt-counter", promise.clone()),
    );
    f.suspended(&caller).await?;
    let loads = f.loads(&caller);

    f.executor.interrupt(&counter).await?;
    f.executor
        .wait_for_status(&counter, AgentStatus::Interrupted, WOKEN_WITHIN)
        .await?;
    f.executor.resume(&counter, false).await?;
    f.complete(&promise).await?;
    let value: u64 = woken(waiting, WOKEN_WITHIN).await?;

    assert_eq!(value, 7);
    assert_eq!(wakes.sent(), 1, "only the result wakes the caller");
    assert_eq!(f.loads(&caller), loads + 1, "the caller loads once more");
    let suspends = f
        .oplog(&caller)
        .await?
        .iter()
        .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Suspend(_)))
        .count();
    assert_eq!(suspends, 1, "the interrupt did not resume the caller");
    assert_eq!(f.target_runs(&counter).await?, 1);
    Ok(())
}

/// A caller that the fallback resumes and that suspends again registers at every suspension, but
/// the target records the waiter once, and records one wake for the result.
#[test]
#[timeout("3 minutes")]
async fn repeated_registrations_of_a_waiter_are_recorded_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let wakes = Wakes::default();
    let fallback = Duration::from_secs(1);
    let f = Fixture::start(deps, &context, fixture, wakes.overrides(NEVER, fallback)).await?;
    let (counter, promise) = f.counter("wake-repeat-counter").await?;
    let caller_key = agent_key!("CancelTester", "wake-repeat-caller");
    let caller = f.start_agent(&caller_key).await?;
    let waiting = f.spawn(
        &caller_key,
        &IdempotencyKey::fresh(),
        "await_counter",
        data_value!("wake-repeat-counter", promise.clone()),
    );
    f.suspensions(&caller, 3).await?;

    f.complete(&promise).await?;
    let value: u64 = woken(waiting, WOKEN_WITHIN).await?;
    f.wake_recorded(&counter).await?;

    assert_eq!(value, 7);
    assert_eq!(
        f.waiter_entries(&counter).await?,
        (vec![caller.agent_id], 1),
        "one registration for the waiter and one wake"
    );
    assert_eq!(f.target_runs(&counter).await?, 1);
    Ok(())
}

/// A fork of the target does not carry its registrations: at the position of a registration
/// the fork's oplog holds `RpcWaitersWoken`, so the fork never wakes the source's waiters.
#[test]
#[timeout("3 minutes")]
async fn a_fork_of_the_target_carries_no_registration(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let wakes = Wakes::default();
    let f =
        Fixture::start_with_local_resume(deps, &context, fixture, wakes.overrides(NEVER, NEVER))
            .await?;
    let (counter, promise) = f.counter("wake-fork-counter").await?;
    let caller_key = agent_key!("CancelTester", "wake-fork-caller");
    let caller = f.start_agent(&caller_key).await?;
    let waiting = f.spawn(
        &caller_key,
        &IdempotencyKey::fresh(),
        "await_counter",
        data_value!("wake-fork-counter", promise.clone()),
    );
    f.suspended(&caller).await?;
    let source_oplog = f.oplog(&counter).await?;
    let registration = source_oplog
        .iter()
        .find(|entry| matches!(&entry.entry, PublicOplogEntry::RpcWaiterRegistered(_)))
        .map(|entry| entry.oplog_index)
        .expect("the target records the registration");
    let cut = source_oplog
        .last()
        .expect("the oplog is not empty")
        .oplog_index;

    let fork = f.executor.fork_worker(&counter, cut).await?;

    let fork_oplog = f.oplog(&fork).await?;
    assert!(
        !fork_oplog
            .iter()
            .any(|entry| matches!(&entry.entry, PublicOplogEntry::RpcWaiterRegistered(_))),
        "the fork carries no registration"
    );
    let at_registration = fork_oplog
        .iter()
        .find(|entry| entry.oplog_index == registration)
        .expect("the fork keeps the source's positions");
    assert!(matches!(
        &at_registration.entry,
        PublicOplogEntry::RpcWaitersWoken(_)
    ));
    f.complete(&promise).await?;
    let value: u64 = woken(waiting, WOKEN_WITHIN).await?;
    assert_eq!(value, 7);
    assert_eq!(wakes.sent(), 1, "the source's result wakes the caller once");
    Ok(())
}
