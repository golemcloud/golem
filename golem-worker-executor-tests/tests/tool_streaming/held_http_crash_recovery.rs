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

//! A crash while a P3 HTTP GET is in flight, after a completed durable wait and alongside a
//! pending long durable watchdog, must replay by resending the GET and complete the original
//! invocation. The same sequence runs as an agent method, as a tool provided by the owner's
//! component, and as a tool provided by a separate component. Controls drop either the watchdog
//! or the initial wait.
//!
//! Replay claims each `wait-for` `Start` by the invocation id of the guest call that recorded it.
//! In the natural order the initial wait's host task usually reaches its claim first; one case
//! holds it back so that the watchdog claims first, which must not change which `Start` each
//! wait receives.
//!
//! `HELD_HTTP_CRASH_REPETITIONS` repeats every case on fresh owners in one executor.

use super::support::{
    CALLER_AGENT_TYPE, RESTART_CALL_TIMEOUT, canonical_command_input, extracted_metadata,
    provider_tool, rust_provider_deployment,
};
use super::*;
use anyhow::Context;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::schema::tool::Tool;
use golem_test_framework::dsl::poll_until;
use golem_test_framework::oplog::OplogView;
use golem_worker_executor_test_utils::ReplayAdmissionGateHandle;
use std::time::Instant;
use test_r::test;

const NAP_MS: u32 = 300;
const WATCHDOG_MS: u32 = 600_000;
pub(super) const CHECKPOINT_RESPONSE: &str = "checkpoint";
const CLOCK_RACE_TOOL: &str = "clock-race";
const HTTP_SEND_FN: &str = "http::client::send";
const WAIT_FOR_FN: &str = "clocks::monotonic-clock::wait-for";
const FIRST_GET_TIMEOUT: Duration = Duration::from_secs(30);
const RESENT_GET_TIMEOUT: Duration = Duration::from_secs(30);
const IN_FLIGHT_START_TIMEOUT: Duration = Duration::from_secs(10);
/// How often the test commits and reads the owner oplog while it waits for the in-flight window.
const IN_FLIGHT_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// The order in which the two replayed `wait-for` calls reach their `Start` claims.
#[derive(Clone, Copy, Debug)]
enum ClaimOrder {
    /// Host scheduling decides.
    Natural,
    /// The first wait to reach its claim (the initial wait in guest call order) is held until the
    /// second one (the watchdog) has claimed its `Start`.
    WatchdogFirst,
}

fn repetitions() -> usize {
    std::env::var("HELD_HTTP_CRASH_REPETITIONS")
        .ok()
        .map(|value| {
            value
                .parse()
                .expect("HELD_HTTP_CRASH_REPETITIONS is a positive number")
        })
        .unwrap_or(1)
}

/// Holds every `GET /checkpoint` until released and records each arrival.
pub(super) struct HeldCheckpointServer {
    port: u16,
    started: Instant,
    arrivals: tokio::sync::watch::Receiver<Vec<Duration>>,
    release: tokio::sync::watch::Sender<bool>,
    _task: tokio_util::task::AbortOnDropHandle<()>,
}

#[derive(Clone)]
struct HeldCheckpointState {
    started: Instant,
    arrivals: Arc<tokio::sync::watch::Sender<Vec<Duration>>>,
    release: tokio::sync::watch::Receiver<bool>,
}

async fn held_checkpoint(State(state): State<HeldCheckpointState>) -> &'static str {
    let elapsed = state.started.elapsed();
    state
        .arrivals
        .send_modify(|arrivals| arrivals.push(elapsed));
    let mut release = state.release.clone();
    release
        .wait_for(|released| *released)
        .await
        .expect("checkpoint release sender is alive");
    CHECKPOINT_RESPONSE
}

impl HeldCheckpointServer {
    pub(super) async fn start() -> anyhow::Result<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let started = Instant::now();
        let (arrivals_tx, arrivals) = tokio::sync::watch::channel(Vec::new());
        let (release, release_rx) = tokio::sync::watch::channel(false);
        let app = Router::new()
            .route("/checkpoint", get(held_checkpoint))
            .with_state(HeldCheckpointState {
                started,
                arrivals: Arc::new(arrivals_tx),
                release: release_rx,
            });
        let task = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve held checkpoint requests");
        }));
        Ok(Self {
            port,
            started,
            arrivals,
            release,
            _task: task,
        })
    }

    pub(super) fn authority(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    pub(super) fn arrival_count(&self) -> usize {
        self.arrivals.borrow().len()
    }

    pub(super) async fn wait_for_arrivals(
        &mut self,
        count: usize,
        timeout: Duration,
    ) -> anyhow::Result<()> {
        let arrivals = &mut self.arrivals;
        let reached = within(timeout, format!("GET /checkpoint #{count}"), async move {
            arrivals
                .wait_for(|arrivals| arrivals.len() >= count)
                .await
                .map(|_| ())
        })
        .await;
        match reached {
            Ok(result) => Ok(result?),
            Err(error) => anyhow::bail!("{error}; observed {}", self.arrival_count()),
        }
    }

    pub(super) fn release(&self) {
        self.release.send_replace(true);
    }

    fn observations(&self) -> String {
        format!(
            "server uptime {:?}; released {}; GET /checkpoint arrivals at {:?}",
            self.started.elapsed(),
            *self.release.borrow(),
            *self.arrivals.borrow()
        )
    }
}

#[derive(Clone, Copy, Debug)]
enum Form {
    AgentMethod,
    OwnerComponentTool,
    SeparateComponentTool,
}

struct Fixture {
    executor: TestWorkerExecutor,
    owner_component: ComponentDto,
    owner_type: &'static str,
    clock_race: Option<Tool>,
    caller: Caller,
}

/// An owner agent of the fixture.
struct Owner {
    agent: ParsedAgentKey,
    worker_id: OwnedAgentId,
}

/// One repetition of a case: its owner, the idempotency key of the original invocation and the
/// arguments of `nap_then_fetch`.
struct HeldGetRun {
    form: Form,
    owner: Owner,
    key: IdempotencyKey,
    nap_ms: u32,
    authority: String,
    watchdog_ms: u32,
}

async fn fixture(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    form: Form,
) -> anyhow::Result<Fixture> {
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        context,
        TestExecutorOverrides::default().with_environment_state(&environment_state),
    )
    .await?;
    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
        .store()
        .await?;
    let (owner_component, owner_type) = match form {
        Form::AgentMethod | Form::OwnerComponentTool => {
            (provider_component.clone(), "NapFetchOwner")
        }
        Form::SeparateComponentTool => (
            executor
                .component_dep(&context.default_environment_id, caller)
                .store()
                .await?,
            CALLER_AGENT_TYPE,
        ),
    };
    let clock_race = match form {
        Form::AgentMethod => None,
        Form::OwnerComponentTool | Form::SeparateComponentTool => {
            let metadata = extracted_metadata(deps, &provider.wasm_name).await?;
            let clock_race = provider_tool(&metadata.tools, CLOCK_RACE_TOOL)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("provider does not export clock-race"))?;
            environment_state.set_tool_deployment(
                context.default_environment_id,
                owner_component.id,
                owner_component.revision,
                Some(
                    rust_provider_deployment(
                        context.account_id,
                        &provider_component,
                        metadata.tools,
                    )
                    .bound_to(owner_type)
                    .build(),
                ),
            );
            Some(clock_race)
        }
    };
    Ok(Fixture {
        executor,
        owner_component,
        owner_type,
        clock_race,
        caller: callers::account(context.account_id),
    })
}

pub(super) fn external_tool_string(output: AgentInvocationResult) -> anyhow::Result<String> {
    let AgentInvocationResult::ExternalTool { result: Ok(result) } = output else {
        anyhow::bail!("expected a successful external tool result, got {output:?}");
    };
    match result.result.map(|value| value.into_parts().1) {
        Some(SchemaValue::String(value)) => Ok(value),
        other => anyhow::bail!("expected a string tool result, got {other:?}"),
    }
}

/// Calls `clock-race <command>` of `worker_id` from outside with `key` and `input`, and returns
/// its string result.
async fn invoke_clock_race(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    key: IdempotencyKey,
    command: &str,
    input: TypedSchemaValue,
    caller: Caller,
) -> anyhow::Result<String> {
    let fingerprint = executor.get_worker_metadata(worker_id).await?.fingerprint;
    let output = executor
        .invoke_external_tool(
            &worker_id.agent_id,
            fingerprint,
            key,
            ToolName::try_from(CLOCK_RACE_TOOL).unwrap(),
            vec![command.to_string()],
            input,
            InvocationContextStack::fresh(),
            caller,
            None,
        )
        .await?;
    external_tool_string(output.result)
}

impl Fixture {
    async fn start_owner(&self, name: &str) -> anyhow::Result<Owner> {
        let agent = agent_key!(self.owner_type, name.to_string());
        let worker_id = self
            .executor
            .start_agent(&self.owner_component.id, agent.clone())
            .await?;
        Ok(Owner { agent, worker_id })
    }

    fn clock_race(&self) -> &Tool {
        self.clock_race.as_ref().expect("tool form has clock-race")
    }

    fn nap_then_fetch_input(&self, run: &HeldGetRun) -> anyhow::Result<TypedSchemaValue> {
        canonical_command_input(
            self.clock_race(),
            "nap-then-fetch",
            vec![
                ("nap_ms", SchemaValue::U32(run.nap_ms)),
                ("authority", SchemaValue::String(run.authority.clone())),
                ("watchdog_ms", SchemaValue::U32(run.watchdog_ms)),
            ],
        )
    }

    /// Starts `nap_then_fetch` without awaiting its result.
    async fn trigger(
        &self,
        run: &HeldGetRun,
    ) -> anyhow::Result<Option<tokio::task::JoinHandle<anyhow::Result<String>>>> {
        match run.form {
            Form::AgentMethod => {
                self.executor
                    .invoke_agent_with_key(
                        &self.owner_component,
                        &run.owner.agent,
                        &run.key,
                        "nap_then_fetch",
                        data_value!(run.nap_ms, run.authority.clone(), run.watchdog_ms),
                    )
                    .await?;
                Ok(None)
            }
            Form::OwnerComponentTool | Form::SeparateComponentTool => {
                let input = self.nap_then_fetch_input(run)?;
                let executor = self.executor.clone();
                let worker_id = run.owner.worker_id.clone();
                let key = run.key.clone();
                let caller = self.caller.clone();
                Ok(Some(tokio::spawn(async move {
                    invoke_clock_race(&executor, &worker_id, key, "nap-then-fetch", input, caller)
                        .await
                })))
            }
        }
    }

    /// Awaits the result recorded under the key of `run`, attaching to the original invocation.
    async fn await_original(&self, run: &HeldGetRun) -> anyhow::Result<String> {
        match run.form {
            Form::AgentMethod => Ok(self
                .executor
                .invoke_and_await_agent_with_key(
                    &self.owner_component,
                    &run.owner.agent,
                    &run.key,
                    "nap_then_fetch",
                    data_value!(run.nap_ms, run.authority.clone(), run.watchdog_ms),
                )
                .await?
                .into_typed::<String>()?),
            Form::OwnerComponentTool | Form::SeparateComponentTool => {
                let input = self.nap_then_fetch_input(run)?;
                invoke_clock_race(
                    &self.executor,
                    &run.owner.worker_id,
                    run.key.clone(),
                    "nap-then-fetch",
                    input,
                    self.caller.clone(),
                )
                .await
            }
        }
    }

    async fn follow_up(&self, form: Form, owner: &Owner) -> anyhow::Result<String> {
        match form {
            Form::AgentMethod => Ok(self
                .executor
                .invoke_and_await_agent(
                    &self.owner_component,
                    &owner.agent,
                    "follow_up",
                    data_value!(),
                )
                .await?
                .into_typed::<String>()?),
            Form::OwnerComponentTool | Form::SeparateComponentTool => {
                let input = canonical_command_input(self.clock_race(), "follow-up", Vec::new())?;
                invoke_clock_race(
                    &self.executor,
                    &owner.worker_id,
                    IdempotencyKey::fresh(),
                    "follow-up",
                    input,
                    self.caller.clone(),
                )
                .await
            }
        }
    }

    async fn diagnostics(
        &self,
        worker_id: &OwnedAgentId,
        server: &HeldCheckpointServer,
        pre_crash_oplog: &Option<Vec<PublicOplogEntryWithIndex>>,
    ) -> String {
        let mut report = String::new();
        match self.executor.get_worker_metadata(worker_id).await {
            Ok(metadata) => report.push_str(&format!(
                "worker {worker_id}: status {:?}, retry count {}, pending invocations {}, last error kind {:?}, last error {:?}\n",
                metadata.status,
                metadata.retry_count,
                metadata.pending_invocation_count,
                metadata.last_error_kind,
                metadata.last_error,
            )),
            Err(error) => report.push_str(&format!("worker metadata unavailable: {error:#}\n")),
        }
        report.push_str(&server.observations());
        report.push('\n');
        if let Some(oplog) = pre_crash_oplog {
            report.push_str("oplog at the crash:\n");
            for entry in oplog {
                report.push_str(&format!("  {entry:?}\n"));
            }
        }
        match self
            .executor
            .get_oplog(worker_id, OplogIndex::INITIAL)
            .await
        {
            Ok(oplog) => {
                report.push_str("oplog now:\n");
                for entry in oplog {
                    report.push_str(&format!("  {entry:?}\n"));
                }
            }
            Err(error) => report.push_str(&format!("oplog unavailable: {error:#}\n")),
        }
        report
    }

    /// Commits the owner oplog until it holds the `http::client::send` `Start` of the held GET
    /// without a terminal, and checks the surrounding window: the initial wait completed and was
    /// delivered, and the watchdog wait is still open.
    async fn persist_in_flight_window(
        &self,
        worker_id: &OwnedAgentId,
        nap_ms: u32,
        watchdog_ms: u32,
    ) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        poll_until(
            IN_FLIGHT_START_TIMEOUT,
            IN_FLIGHT_POLL_INTERVAL,
            "the in-flight window of the held GET",
            || async move {
                self.executor.commit_oplog(&worker_id.agent_id).await?;
                let oplog = self
                    .executor
                    .get_oplog(worker_id, OplogIndex::INITIAL)
                    .await?;
                let terminated = |start: OplogIndex| oplog.call(start).terminal_count() > 0;
                let delivered = |start: OplogIndex| !oplog.call(start).deliveries.is_empty();
                let starts = |function_name: &str| {
                    oplog
                        .starts_of(function_name)
                        .into_iter()
                        .map(|entry| entry.oplog_index)
                        .collect::<Vec<_>>()
                };
                let sends = starts(HTTP_SEND_FN);
                let no_held_send = format!(
                    "the held GET has no single unterminated `http::client::send` Start: {sends:?}"
                );
                let [send] = sends.as_slice() else {
                    anyhow::ensure!(sends.len() <= 1, no_held_send);
                    return Ok(Err(no_held_send));
                };
                if terminated(*send) {
                    return Ok(Err(no_held_send));
                }
                let waits = starts(WAIT_FOR_FN);
                let open_waits = waits.iter().filter(|wait| !terminated(**wait)).count();
                let completed_waits = waits
                    .iter()
                    .filter(|wait| **wait < *send && terminated(**wait) && delivered(**wait))
                    .count();
                let expected_open = usize::from(watchdog_ms > 0);
                let expected_completed = usize::from(nap_ms > 0);
                // Without an initial wait the send and the watchdog start concurrently, so the
                // watchdog's `Start` can still be on its way to the oplog.
                if open_waits == expected_open && completed_waits == expected_completed {
                    Ok(Ok(oplog))
                } else {
                    Ok(Err(format!(
                        "in-flight window has {open_waits} open and {completed_waits} completed waits, \
                         expected {expected_open} open and {expected_completed} completed"
                    )))
                }
            },
        )
        .await
    }

    /// Arms the replay gates of [`ClaimOrder::WatchdogFirst`] before the crash, so that no
    /// replayed wait can pass its claim before the gates are in place.
    fn arm_watchdog_first_gates(&self, worker_id: &OwnedAgentId) -> WatchdogFirstGates {
        let wait = |stage| {
            self.executor.gate_next_replay_access_admission(
                &worker_id.agent_id,
                "monotonic-clock::wait-for",
                stage,
            )
        };
        WatchdogFirstGates {
            first_wait: wait(ReplayAdmissionStage::BeforeScope),
            second_wait: wait(ReplayAdmissionStage::BeforeScope),
            second_wait_claimed: wait(ReplayAdmissionStage::AfterStart),
        }
    }

    async fn crash_while_get_is_held(
        &self,
        form: Form,
        owner_name: &str,
        nap_ms: u32,
        watchdog_ms: u32,
        claim_order: ClaimOrder,
    ) -> anyhow::Result<()> {
        let mut server = HeldCheckpointServer::start().await?;
        let run = HeldGetRun {
            form,
            authority: server.authority(),
            owner: self.start_owner(owner_name).await?,
            key: IdempotencyKey::fresh(),
            nap_ms,
            watchdog_ms,
        };
        let mut pre_crash_oplog = None;
        let mut original_waiter = None;

        let outcome = async {
            self.crash_during_held_get(
                &run,
                &mut server,
                claim_order,
                &mut pre_crash_oplog,
                &mut original_waiter,
            )
            .await?;
            self.assert_original_completes(&run, &server).await?;
            self.assert_follow_up_settles(&run).await?;
            self.assert_settled_restart_replays(&run, &server).await
        }
        .await;

        if let Err(error) = outcome {
            let report = self
                .diagnostics(&run.owner.worker_id, &server, &pre_crash_oplog)
                .await;
            let original = match original_waiter {
                Some(waiter) if waiter.is_finished() => format!("{:?}", waiter.await),
                Some(waiter) => {
                    waiter.abort();
                    "still pending".to_string()
                }
                None => "awaited by idempotency key".to_string(),
            };
            eprintln!(
                "held HTTP crash case {form:?} nap={nap_ms} watchdog={watchdog_ms} {claim_order:?} owner={owner_name} failed: {error:#}\noriginal waiter: {original}\n{report}"
            );
            return Err(error.context(format!(
                "{form:?} nap={nap_ms} watchdog={watchdog_ms} {claim_order:?} owner={owner_name}; original waiter: {original}\n{report}"
            )));
        }
        if let Some(waiter) = original_waiter {
            // The crash may end the first in-process waiter; the key lookup above is the
            // authoritative result of the original invocation.
            let _ = waiter.await;
        }
        Ok(())
    }

    /// Starts the original invocation, crashes the owner while its GET is held after the
    /// in-flight window is persisted, and releases the GET once replay has resent it.
    async fn crash_during_held_get(
        &self,
        run: &HeldGetRun,
        server: &mut HeldCheckpointServer,
        claim_order: ClaimOrder,
        pre_crash_oplog: &mut Option<Vec<PublicOplogEntryWithIndex>>,
        original_waiter: &mut Option<tokio::task::JoinHandle<anyhow::Result<String>>>,
    ) -> anyhow::Result<()> {
        let worker_id = &run.owner.worker_id;
        *original_waiter = self.trigger(run).await?;
        server.wait_for_arrivals(1, FIRST_GET_TIMEOUT).await?;
        *pre_crash_oplog = Some(
            self.persist_in_flight_window(worker_id, run.nap_ms, run.watchdog_ms)
                .await?,
        );
        let gates = match claim_order {
            ClaimOrder::Natural => None,
            ClaimOrder::WatchdogFirst => Some(self.arm_watchdog_first_gates(worker_id)),
        };
        self.executor.simulated_crash(worker_id).await?;
        if let Some(gates) = gates {
            gates.release_watchdog_first().await?;
        }
        server
            .wait_for_arrivals(2, RESENT_GET_TIMEOUT)
            .await
            .context("replay did not resend the held GET")?;
        server.release();
        Ok(())
    }

    /// The original invocation completes with the response of the resent GET, and the GET was
    /// sent exactly twice.
    async fn assert_original_completes(
        &self,
        run: &HeldGetRun,
        server: &HeldCheckpointServer,
    ) -> anyhow::Result<()> {
        let result = within(
            RESTART_CALL_TIMEOUT,
            "the original invocation",
            self.await_original(run),
        )
        .await??;
        anyhow::ensure!(
            result == format!("200 {CHECKPOINT_RESPONSE}"),
            "original invocation returned {result:?}"
        );
        anyhow::ensure!(
            server.arrival_count() == 2,
            "expected the held GET and exactly one resend, observed {}",
            server.arrival_count()
        );
        Ok(())
    }

    /// A follow-up invocation finds the owner settled and not failed.
    async fn assert_follow_up_settles(&self, run: &HeldGetRun) -> anyhow::Result<()> {
        let follow_up = within(
            RESTART_CALL_TIMEOUT,
            "the follow-up invocation",
            self.follow_up(run.form, &run.owner),
        )
        .await??;
        anyhow::ensure!(
            follow_up == "settled",
            "follow-up invocation returned {follow_up:?}"
        );
        let status = self
            .executor
            .get_worker_metadata(&run.owner.worker_id)
            .await?
            .status;
        anyhow::ensure!(
            status != AgentStatus::Failed,
            "owner is {status:?} after a successful follow-up"
        );
        Ok(())
    }

    /// A restart after settlement replays the completed history, including the resent GET,
    /// without sending it again, and the resent GET completed under the recorded `Start`.
    async fn assert_settled_restart_replays(
        &self,
        run: &HeldGetRun,
        server: &HeldCheckpointServer,
    ) -> anyhow::Result<()> {
        let worker_id = &run.owner.worker_id;
        self.executor.simulated_crash(worker_id).await?;
        let replayed_follow_up = within(
            RESTART_CALL_TIMEOUT,
            "the follow-up invocation after a settled restart",
            self.follow_up(run.form, &run.owner),
        )
        .await??;
        anyhow::ensure!(
            replayed_follow_up == "settled",
            "follow-up invocation after a settled restart returned {replayed_follow_up:?}"
        );
        anyhow::ensure!(
            server.arrival_count() == 2,
            "replay of the completed GET must not resend it, observed {} GETs",
            server.arrival_count()
        );
        let status = self.executor.get_worker_metadata(worker_id).await?.status;
        anyhow::ensure!(
            status != AgentStatus::Failed,
            "owner is {status:?} after a settled restart"
        );
        self.executor.check_oplog_is_queryable(worker_id).await?;
        let oplog = self
            .executor
            .get_oplog(worker_id, OplogIndex::INITIAL)
            .await?;
        let sends = oplog
            .starts_of(HTTP_SEND_FN)
            .into_iter()
            .map(|entry| entry.oplog_index)
            .collect::<Vec<_>>();
        let [send] = sends.as_slice() else {
            anyhow::bail!(
                "the resent GET must complete under the recorded Start, found sends at {sends:?}"
            );
        };
        let send_ends = oplog.call(*send).ends.len();
        anyhow::ensure!(
            send_ends == 1,
            "the recorded GET Start at {send} has {send_ends} End entries"
        );
        Ok(())
    }
}

struct WatchdogFirstGates {
    first_wait: ReplayAdmissionGateHandle,
    second_wait: ReplayAdmissionGateHandle,
    /// While the first wait is held before its claim, the only wait that can claim a `Start` is
    /// the second one.
    second_wait_claimed: ReplayAdmissionGateHandle,
}

impl WatchdogFirstGates {
    async fn release_watchdog_first(mut self) -> anyhow::Result<()> {
        within(
            SETTLE_TIMEOUT,
            "the first replayed wait to reach its claim",
            self.first_wait.entered(),
        )
        .await?;
        within(
            SETTLE_TIMEOUT,
            "the second replayed wait to reach its claim",
            self.second_wait.entered(),
        )
        .await?;
        self.second_wait.release();
        within(
            SETTLE_TIMEOUT,
            "the second replayed wait to claim its Start",
            self.second_wait_claimed.entered(),
        )
        .await?;
        self.first_wait.release();
        self.second_wait_claimed.release();
        Ok(())
    }
}

async fn run_case(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    form: Form,
    nap_ms: u32,
    watchdog_ms: u32,
    claim_order: ClaimOrder,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let fixture = fixture(deps, &context, provider, caller, form).await?;
    let repetitions = repetitions();
    let mut failures = Vec::new();
    for repetition in 0..repetitions {
        let owner_name =
            format!("held-http-{form:?}-{nap_ms}-{watchdog_ms}-{claim_order:?}-{repetition}");
        if let Err(error) = fixture
            .crash_while_get_is_held(form, &owner_name, nap_ms, watchdog_ms, claim_order)
            .await
        {
            failures.push(format!("{error:#}"));
        }
    }
    eprintln!(
        "held HTTP crash case {form:?} nap={nap_ms} watchdog={watchdog_ms} {claim_order:?}: {} of {repetitions} repetitions failed",
        failures.len()
    );
    anyhow::ensure!(
        failures.is_empty(),
        "{} of {repetitions} repetitions failed:\n{}",
        failures.len(),
        failures.join("\n\n")
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("30m")]
async fn agent_method_resends_held_get_after_crash_with_pending_watchdog(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_case(
        last_unique_id,
        deps,
        provider,
        caller,
        Form::AgentMethod,
        NAP_MS,
        WATCHDOG_MS,
        ClaimOrder::Natural,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("30m")]
async fn agent_method_resends_held_get_when_the_watchdog_claims_first(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_case(
        last_unique_id,
        deps,
        provider,
        caller,
        Form::AgentMethod,
        NAP_MS,
        WATCHDOG_MS,
        ClaimOrder::WatchdogFirst,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("30m")]
async fn owner_component_tool_resends_held_get_when_the_watchdog_claims_first(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_case(
        last_unique_id,
        deps,
        provider,
        caller,
        Form::OwnerComponentTool,
        NAP_MS,
        WATCHDOG_MS,
        ClaimOrder::WatchdogFirst,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("30m")]
async fn owner_component_tool_resends_held_get_after_crash_with_pending_watchdog(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_case(
        last_unique_id,
        deps,
        provider,
        caller,
        Form::OwnerComponentTool,
        NAP_MS,
        WATCHDOG_MS,
        ClaimOrder::Natural,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("30m")]
async fn separate_component_tool_resends_held_get_after_crash_with_pending_watchdog(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_case(
        last_unique_id,
        deps,
        provider,
        caller,
        Form::SeparateComponentTool,
        NAP_MS,
        WATCHDOG_MS,
        ClaimOrder::Natural,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("30m")]
async fn agent_method_resends_held_get_after_crash_without_watchdog(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_case(
        last_unique_id,
        deps,
        provider,
        caller,
        Form::AgentMethod,
        NAP_MS,
        0,
        ClaimOrder::Natural,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("30m")]
async fn owner_component_tool_resends_held_get_after_crash_without_watchdog(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_case(
        last_unique_id,
        deps,
        provider,
        caller,
        Form::OwnerComponentTool,
        NAP_MS,
        0,
        ClaimOrder::Natural,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("30m")]
async fn separate_component_tool_resends_held_get_after_crash_without_watchdog(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_case(
        last_unique_id,
        deps,
        provider,
        caller,
        Form::SeparateComponentTool,
        NAP_MS,
        0,
        ClaimOrder::Natural,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("30m")]
async fn agent_method_resends_held_get_after_crash_without_initial_wait(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_case(
        last_unique_id,
        deps,
        provider,
        caller,
        Form::AgentMethod,
        0,
        WATCHDOG_MS,
        ClaimOrder::Natural,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("30m")]
async fn owner_component_tool_resends_held_get_after_crash_without_initial_wait(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_case(
        last_unique_id,
        deps,
        provider,
        caller,
        Form::OwnerComponentTool,
        0,
        WATCHDOG_MS,
        ClaimOrder::Natural,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("30m")]
async fn separate_component_tool_resends_held_get_after_crash_without_initial_wait(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_case(
        last_unique_id,
        deps,
        provider,
        caller,
        Form::SeparateComponentTool,
        0,
        WATCHDOG_MS,
        ClaimOrder::Natural,
    )
    .await
}
