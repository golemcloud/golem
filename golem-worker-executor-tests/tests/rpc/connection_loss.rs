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

//! The streams of a session whose streams end with its connection, after that connection is lost
//! and no later attachment replaces it.

use super::*;
use anyhow::Context;
use golem_api_grpc::proto::golem::workerexecutor::v1::worker_executor_client::WorkerExecutorClient;
use golem_common::model::durable_stream::STREAM_ATTACHMENT_LEASE_TTL_MILLIS;
use golem_common::model::{ScheduleId, ScheduledAction, ShardAssignment, ShardId};
use golem_common::serialization::deserialize;
use golem_worker_executor::storage::scheduler::{ClaimedScheduledAction, SchedulerStorageError};
use golem_worker_executor_test_utils::scheduler_storage_decorator::{
    InnerSchedulerStorage, SchedulerStorageDecorator,
};
use pretty_assertions::assert_eq;
use test_r::test;
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_rpc_rust")]
    PrecompiledComponent
);

const LEASE: Duration = Duration::from_millis(STREAM_ATTACHMENT_LEASE_TTL_MILLIS);
/// How much later than the loss the test may observe the scheduled deadline.
const SCHEDULING_TOLERANCE: Duration = Duration::from_secs(5);
/// Longer than the executor needs to find that a peer does not answer its pings.
const SILENT_PEER_TIMEOUT: Duration = Duration::from_secs(40);

/// Records the deadline of every connection loss that the executor schedules, and makes the
/// action due at once. The executor claims no action until `let_the_lease_pass`.
#[derive(Debug)]
struct LeaseTimer {
    passed: tokio::sync::watch::Sender<bool>,
    losses: tokio::sync::watch::Sender<Vec<ScheduledLoss>>,
}

#[derive(Clone, Debug)]
struct ScheduledLoss {
    id: ScheduleId,
    epoch: u64,
    delay: Duration,
    delivered: bool,
}

impl LeaseTimer {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            passed: tokio::sync::watch::Sender::new(false),
            losses: tokio::sync::watch::Sender::new(Vec::new()),
        })
    }

    fn overrides(self: &Arc<Self>) -> TestExecutorOverrides {
        TestExecutorOverrides {
            wrap_scheduler_storage: Some(self.clone().wrap_scheduler_storage()),
            ..TestExecutorOverrides::default()
        }
    }

    fn let_the_lease_pass(&self) {
        self.passed.send_replace(true);
    }

    async fn wait_for(
        &self,
        what: &str,
        predicate: impl Fn(&ScheduledLoss) -> bool,
    ) -> anyhow::Result<ScheduledLoss> {
        self.wait_at_most(GATE_TIMEOUT, what, predicate).await
    }

    async fn wait_at_most(
        &self,
        timeout: Duration,
        what: &str,
        predicate: impl Fn(&ScheduledLoss) -> bool,
    ) -> anyhow::Result<ScheduledLoss> {
        let mut losses = self.losses.subscribe();
        let losses = within(
            timeout,
            what,
            losses.wait_for(|losses| losses.iter().any(&predicate)),
        )
        .await??;
        Ok(losses.iter().find(|loss| predicate(loss)).unwrap().clone())
    }
}

#[async_trait::async_trait]
impl SchedulerStorageDecorator for LeaseTimer {
    async fn insert(
        &self,
        inner: &InnerSchedulerStorage,
        schedule_id: ScheduleId,
        due_at: jiff::Timestamp,
        shard_id: ShardId,
        action: &[u8],
    ) -> Result<(), SchedulerStorageError> {
        let ScheduledAction::EndDisconnectedSessionStreams { epoch, .. } =
            deserialize::<ScheduledAction>(action).unwrap()
        else {
            return inner.insert(schedule_id, due_at, shard_id, action).await;
        };
        let now = jiff::Timestamp::now();
        inner.insert(schedule_id, now, shard_id, action).await?;
        self.losses.send_modify(|losses| {
            losses.push(ScheduledLoss {
                id: schedule_id,
                epoch,
                delay: due_at.duration_since(now).unsigned_abs(),
                delivered: false,
            })
        });
        Ok(())
    }

    async fn claim_due(
        &self,
        inner: &InnerSchedulerStorage,
        now: jiff::Timestamp,
        assignment: &ShardAssignment,
        limit: u32,
        lease_ttl: Duration,
    ) -> Result<Vec<ClaimedScheduledAction>, SchedulerStorageError> {
        if !*self.passed.borrow() {
            return Ok(Vec::new());
        }
        inner.claim_due(now, assignment, limit, lease_ttl).await
    }

    async fn ack(
        &self,
        inner: &InnerSchedulerStorage,
        schedule_id: &ScheduleId,
        lease_owner: uuid::Uuid,
        now: jiff::Timestamp,
    ) -> Result<bool, SchedulerStorageError> {
        let acked = inner.ack(schedule_id, lease_owner, now).await?;
        self.losses.send_modify(|losses| {
            for loss in losses.iter_mut().filter(|loss| loss.id == *schedule_id) {
                loss.delivered = true;
            }
        });
        Ok(acked)
    }
}

/// A guest whose input is open.
struct OpenInput {
    executor: TestWorkerExecutor,
    component: ComponentDto,
    worker: OwnedAgentId,
    start: InvocationStart,
    accepted: InvocationAccepted,
    session: InvocationSession,
}

impl OpenInput {
    /// A guest that has read the item 17 and waits for the next event of its input.
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        fixture: &PrecompiledComponent,
        timer: &Arc<LeaseTimer>,
        streams_end_with_connection: bool,
    ) -> anyhow::Result<Self> {
        let mut open = Self::invoke(
            deps,
            last_unique_id,
            fixture,
            timer,
            "observe_input_terminal",
            streams_end_with_connection,
        )
        .await?;
        open.send_item().await?;
        Ok(open)
    }

    async fn invoke(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        fixture: &PrecompiledComponent,
        timer: &Arc<LeaseTimer>,
        method: &str,
        streams_end_with_connection: bool,
    ) -> anyhow::Result<Self> {
        let ExecutorTest {
            executor,
            component,
            ..
        } = ExecutorTest::start_with_overrides(deps, last_unique_id, fixture, timer.overrides())
            .await?;
        let agent = agent_key!("StreamingRpcTarget", "connection-loss");
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        let fingerprint = executor.get_worker_metadata(&worker).await?.fingerprint;
        let gate = executor
            .invoke_and_await_typed::<PromiseId>(
                &component,
                &agent,
                "create_output_gate",
                data_value!(),
            )
            .await?;
        // The gate is open from the start, so only the input holds the guest.
        executor
            .complete_promise(&worker.environment_id, &gate, Vec::new())
            .await?;
        let key = IdempotencyKey::fresh();
        let mut start = executor
            .invocation(&component, method)
            .on_agent(&worker)
            .idempotency_key(&key)
            .with_request_key()
            .allow_streams()
            .fresh_attempt()
            .expect_fingerprint(fingerprint.0)
            .input_record(vec![
                stream_reference(1),
                gate.to_value().try_into().map_err(anyhow::Error::msg)?,
            ])
            .build()?;
        start.streams_end_with_connection = streams_end_with_connection;
        let mut session = executor.open_session(start.clone()).await?;
        let accepted = session.accepted().await?;
        Ok(Self {
            executor,
            component,
            worker,
            start,
            accepted,
            session,
        })
    }

    async fn next_response(&mut self) -> anyhow::Result<invocation_response::Response> {
        within(GATE_TIMEOUT, "the next response", self.session.next())
            .await??
            .context("the session is open")
    }

    async fn send_item(&mut self) -> anyhow::Result<()> {
        self.session.send_input(1, 0, SchemaValue::U32(17)).await?;
        let acknowledgment = self.next_response().await?;
        assert!(
            matches!(acknowledgment, invocation_response::Response::InputAck(_)),
            "{acknowledgment:?}"
        );
        Ok(())
    }

    async fn result(&self) -> anyhow::Result<Result<u64, String>> {
        let invocation_id = self
            .accepted
            .idempotency_key
            .context("the acceptance names its invocation")?;
        let lookup = self
            .executor
            .lookup(&self.component)
            .on_agent(&self.worker)
            .with_component_id()
            .idempotency_key(&IdempotencyKey::new(
                InvocationId::from(invocation_id).to_string(),
            ))
            .build()?;
        within(SETTLE_TIMEOUT, "the recorded result", async {
            loop {
                let answer = self.executor.invoke_agent_session(lookup.clone()).await?;
                if let Some(invocation_session_result::Result::MethodResult(value)) = answer.result
                {
                    let value = SchemaValue::try_from(value).map_err(anyhow::Error::msg)?;
                    return Result::<u64, String>::from_value(&value).map_err(anyhow::Error::from);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await?
    }
}

fn assert_waits_for_the_lease(loss: &ScheduledLoss) {
    assert!(
        loss.delay <= LEASE && loss.delay > LEASE - SCHEDULING_TOLERANCE,
        "the loss is due after {:?}",
        loss.delay
    );
}

fn assert_interrupted(result: Result<u64, String>) {
    let error = result.expect_err("the guest saw the end of its input");
    assert!(
        error.contains("Interrupted") && error.contains("client connection lost"),
        "the reader exposes the terminal only as text: {error}"
    );
}

#[test]
#[timeout("2 minutes")]
async fn a_lost_connection_interrupts_its_input_after_the_lease(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let timer = LeaseTimer::new();
    let mut open = OpenInput::start(deps, last_unique_id, fixture, &timer, true).await?;

    open.session.close_requests();
    let epoch = open.accepted.epoch;
    let loss = timer
        .wait_for("the scheduled loss", |loss| loss.epoch == epoch)
        .await?;
    assert_waits_for_the_lease(&loss);
    timer.let_the_lease_pass();

    // The guest reads the end of its input, and its invocation completes.
    assert_interrupted(open.result().await?);
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn a_lost_connection_releases_an_agent_that_reads_after_its_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let timer = LeaseTimer::new();
    let mut open = OpenInput::invoke(
        deps,
        last_unique_id,
        fixture,
        &timer,
        "consume_until_failure_in_background",
        true,
    )
    .await?;
    let returned = open.next_response().await?;
    assert!(
        matches!(returned, invocation_response::Response::Result(_)),
        "{returned:?}"
    );
    open.send_item().await?;

    open.session.close_requests();
    let epoch = open.accepted.epoch;
    timer
        .wait_for("the scheduled loss", |loss| loss.epoch == epoch)
        .await?;
    timer.let_the_lease_pass();

    // The serial agent answers only after its background reader stopped.
    let observed = within(
        SETTLE_TIMEOUT,
        "the next invocation",
        open.executor.invoke_and_await_typed::<Vec<u32>>(
            &open.component,
            &agent_key!("StreamingRpcTarget", "connection-loss"),
            "observed_input",
            data_value!(),
        ),
    )
    .await??;
    assert_eq!(observed, vec![17]);
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn a_lost_attachment_of_a_session_client_keeps_its_input_open(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let timer = LeaseTimer::new();
    timer.let_the_lease_pass();
    let mut open = OpenInput::start(deps, last_unique_id, fixture, &timer, false).await?;

    open.session.close_requests();
    wait_for_detached_session(&open.executor, &open.worker, open.accepted.epoch).await?;
    let mut resumed = open
        .executor
        .resume_session(resume_attach(&open.start, &open.accepted))
        .await?;
    resumed.acceptance().await?;
    resumed.finish_input(1, 1).await?;

    // The later attachment ends the input itself: the first one left it open.
    assert_eq!(open.result().await?, Ok(1));
    assert!(
        timer.losses.borrow().is_empty(),
        "no loss is scheduled for a client that can resume"
    );
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn an_attachment_that_replaces_a_lost_one_keeps_the_input_open(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let timer = LeaseTimer::new();
    let mut open = OpenInput::start(deps, last_unique_id, fixture, &timer, true).await?;
    open.session.close_requests();
    let epoch = open.accepted.epoch;
    timer
        .wait_for("the scheduled loss", |loss| loss.epoch == epoch)
        .await?;

    let mut resumed = open
        .executor
        .resume_session(resume_attach(&open.start, &open.accepted))
        .await?;
    resumed.acceptance().await?;
    timer.let_the_lease_pass();
    timer
        .wait_for("the delivered loss", |loss| {
            loss.epoch == epoch && loss.delivered
        })
        .await?;
    resumed.finish_input(1, 1).await?;

    assert_eq!(open.result().await?, Ok(1));
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn a_restarted_executor_interrupts_the_input_of_the_connection_it_lost(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let timer = LeaseTimer::new();
    let mut open = OpenInput::start(deps, last_unique_id, fixture, &timer, true).await?;
    // A suspended agent has no work of its own that makes the next executor load it.
    open.executor
        .wait_for_status(&open.worker, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;

    open.executor = open.executor.restart(Teardown::Drop).await?;
    let loss = timer.wait_for("the scheduled loss", |_| true).await?;
    assert_waits_for_the_lease(&loss);
    timer.let_the_lease_pass();

    assert_interrupted(open.result().await?);
    Ok(())
}

/// A guest that writes the output of a session that lost its connection. It panics unless its
/// next write finds that the reader is gone.
struct OrphanedOutput {
    executor: TestWorkerExecutor,
    component: ComponentDto,
    worker: OwnedAgentId,
    gate: PromiseId,
    session: InvocationSession,
    epoch: u64,
}

impl OrphanedOutput {
    /// Invokes `method`, which goes on when its gate opens.
    async fn invoke(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        fixture: &PrecompiledComponent,
        timer: &Arc<LeaseTimer>,
        method: &str,
    ) -> anyhow::Result<Self> {
        let ExecutorTest {
            executor,
            component,
            ..
        } = ExecutorTest::start_with_overrides(deps, last_unique_id, fixture, timer.overrides())
            .await?;
        let agent = agent_key!("StreamingRpcTarget", "connection-loss");
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        let gate = executor
            .invoke_and_await_typed::<PromiseId>(
                &component,
                &agent,
                "create_output_gate",
                data_value!(),
            )
            .await?;
        let mut start = executor
            .invocation(&component, method)
            .on_agent(&worker)
            .idempotency_key(&IdempotencyKey::fresh())
            .with_request_key()
            .allow_streams()
            .fresh_attempt()
            .input_record(vec![
                gate.to_value().try_into().map_err(anyhow::Error::msg)?,
            ])
            .build()?;
        start.streams_end_with_connection = true;
        let mut session = executor.open_session(start).await?;
        let epoch = session.accepted().await?.epoch;
        Ok(Self {
            executor,
            component,
            worker,
            gate,
            session,
            epoch,
        })
    }

    async fn lose_connection(&mut self, timer: &LeaseTimer) -> anyhow::Result<()> {
        let epoch = self.epoch;
        self.session.close_requests();
        timer
            .wait_for("the scheduled loss", |loss| loss.epoch == epoch)
            .await?;
        timer.let_the_lease_pass();
        timer
            .wait_for("the delivered loss", |loss| {
                loss.epoch == epoch && loss.delivered
            })
            .await?;
        Ok(())
    }

    /// Opens the gate, and checks that the invocation ends without a trap and frees its serial
    /// agent.
    async fn assert_write_finds_no_reader(self) -> anyhow::Result<()> {
        self.executor
            .complete_promise(&self.worker.environment_id, &self.gate, Vec::new())
            .await?;
        let started = within(
            SETTLE_TIMEOUT,
            "the next invocation",
            self.executor.invoke_and_await_typed::<u64>(
                &self.component,
                &agent_key!("StreamingRpcTarget", "connection-loss"),
                "scalar_value",
                data_value!(),
            ),
        )
        .await??;
        assert_eq!(started, 1, "the method ran once");
        Ok(())
    }
}

#[test]
#[timeout("2 minutes")]
async fn a_lost_connection_ends_its_open_output(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let timer = LeaseTimer::new();
    let mut output =
        OrphanedOutput::invoke(deps, last_unique_id, fixture, &timer, "produce_drop_probe").await?;
    within(GATE_TIMEOUT, "the first item", async {
        loop {
            let response = output
                .session
                .next()
                .await?
                .context("the session is open")?;
            if matches!(response, invocation_response::Response::OutputItem(_)) {
                return anyhow::Ok(());
            }
        }
    })
    .await??;

    output.lose_connection(&timer).await?;

    output.assert_write_finds_no_reader().await
}

#[test]
#[timeout("2 minutes")]
async fn a_lost_connection_ends_the_output_that_is_returned_later(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let timer = LeaseTimer::new();
    let mut output = OrphanedOutput::invoke(
        deps,
        last_unique_id,
        fixture,
        &timer,
        "return_drop_probe_after_gate",
    )
    .await?;

    output.lose_connection(&timer).await?;

    output.assert_write_finds_no_reader().await
}

/// Relays one TCP connection to the executor. Once it is silent, it keeps both sockets open and
/// moves no byte, like a host that disappeared.
struct Relay {
    address: String,
    silent: CancellationToken,
    _task: AbortOnDropHandle<()>,
}

impl Relay {
    async fn to(executor: &TestWorkerExecutor) -> anyhow::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = format!("http://{}", listener.local_addr()?);
        let silent = CancellationToken::new();
        let task = tokio::spawn({
            let silent = silent.clone();
            let port = executor.grpc_port();
            async move {
                let (mut client, _) = listener.accept().await.unwrap();
                let mut executor = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut client, &mut executor) => {}
                    _ = silent.cancelled() => std::future::pending().await,
                }
            }
        });
        Ok(Self {
            address,
            silent,
            _task: AbortOnDropHandle::new(task),
        })
    }
}

#[test]
#[timeout("2 minutes")]
async fn a_connection_whose_host_disappears_interrupts_its_input(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let timer = LeaseTimer::new();
    let mut open = OpenInput::start(deps, last_unique_id, fixture, &timer, true).await?;
    let relay = Relay::to(&open.executor).await?;
    let mut client = WorkerExecutorClient::connect(relay.address.clone()).await?;
    open.session.close_requests();
    wait_for_detached_session(&open.executor, &open.worker, open.accepted.epoch).await?;
    let mut relayed = InvocationSession::open(
        invocation_request::Request::ResumeAttach(resume_attach(&open.start, &open.accepted)),
        true,
        |requests| async move { Ok(client.invoke_agent_session(requests).await?.into_inner()) },
    )
    .await?;
    let epoch = relayed.acceptance().await?.epoch;

    relay.silent.cancel();
    let loss = timer
        .wait_at_most(SILENT_PEER_TIMEOUT, "the loss of the silent peer", |loss| {
            loss.epoch == epoch
        })
        .await?;
    assert_waits_for_the_lease(&loss);
    timer.let_the_lease_pass();

    assert_interrupted(open.result().await?);
    Ok(())
}
