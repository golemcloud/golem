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

//! External-tool invocations in the busy period of an agent that is not serial: they overlap the
//! agent's methods and each other, count against the running bound, survive a real restart in
//! flight, and record their terminal after their own work with no `AgentInvocationSettled`. On a
//! serial agent they keep the serial gate.
//!
//! Each tool command waits at a `GET /checkpoint` that the test holds and releases.

use super::external_tool_stdio::{
    ExternalToolSession, RUN_MARKER, StdinClose, start_external_run_of, stdin_close_request,
    stdout_of_a_successful_run,
};
use super::held_http_crash_recovery::{
    CHECKPOINT_RESPONSE, HeldCheckpointServer, external_tool_string,
};
use super::support::canonical_command_input;
use super::*;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::{PublicAgentInvocation, PublicEntityInvocationOperation};
use golem_test_framework::dsl::poll_until;
use golem_test_framework::oplog::OplogView;
use golem_worker_executor_test_utils::callers;
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use test_r::test;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("tool_streaming_rust_provider")]
    PrecompiledComponent
);

const NO_WATCHDOG: u32 = 0;
const ARRIVAL_TIMEOUT: Duration = Duration::from_secs(30);
const COMPLETION_TIMEOUT: Duration = Duration::from_secs(60);
/// How often a test reads the agent metadata while it waits for pending invocations.
const PENDING_POLL_INTERVAL: Duration = Duration::from_millis(50);
const CONCURRENT_OWNER: &str = "ConcurrentNapFetchOwner";
const SERIAL_OWNER: &str = "NapFetchOwner";

type ToolCall = tokio::task::JoinHandle<anyhow::Result<AgentInvocationResult>>;

struct Fixture {
    executor: TestWorkerExecutor,
    component: ComponentDto,
    clock_race: golem_common::schema::tool::Tool,
    caller: golem_common::model::caller::Caller,
}

struct Owner {
    agent: ParsedAgentKey,
    worker_id: OwnedAgentId,
}

async fn fixture(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    provider: &PrecompiledComponent,
    running_bound: Option<NonZeroUsize>,
) -> anyhow::Result<Fixture> {
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            configure: running_bound.map(|bound| {
                Arc::new(
                    move |config: &mut golem_worker_executor::services::golem_config::GolemConfig| {
                        config.limits.max_running_invocations_per_agent = bound;
                    },
                ) as Arc<_>
            }),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, provider)
        .store()
        .await?;
    let metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", provider.wasm_name)),
        false,
        true,
    )
    .await?;
    let clock_race = metadata
        .tools
        .iter()
        .find(|tool| {
            tool.commands
                .nodes
                .first()
                .is_some_and(|root| root.name == "clock-race")
        })
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("provider does not export clock-race"))?;
    let owner_state = |owner_type| {
        ToolDeployment::new(context.account_id, &component)
            .provider_name("golem-it:tool-streaming-rust-provider")
            .tools(metadata.tools.clone())
            .bound_to(owner_type)
            .build()
    };
    let mut state = owner_state(CONCURRENT_OWNER);
    state
        .tool_bindings
        .extend(owner_state(SERIAL_OWNER).tool_bindings);
    for binding in state
        .tool_bindings
        .values_mut()
        .flat_map(|bindings| bindings.values_mut())
    {
        binding.filesystem_access = ToolFilesystemAccess::Allowed;
    }
    environment_state.set_tool_deployment(
        context.default_environment_id,
        component.id,
        component.revision,
        Some(state),
    );
    Ok(Fixture {
        executor,
        component,
        clock_race,
        caller: callers::account(context.account_id),
    })
}

impl Fixture {
    async fn owner(&self, owner_type: &str, name: &str) -> anyhow::Result<Owner> {
        let agent = agent_key!(owner_type, name.to_string());
        let worker_id = self
            .executor
            .start_agent(&self.component.id, agent.clone())
            .await?;
        Ok(Owner { agent, worker_id })
    }

    /// Starts the tool command `command` on `owner` without awaiting it.
    async fn start_tool(
        &self,
        owner: &Owner,
        key: &IdempotencyKey,
        command: &str,
        values: Vec<(&str, SchemaValue)>,
    ) -> anyhow::Result<ToolCall> {
        let input = canonical_command_input(&self.clock_race, command, values)?;
        let executor = self.executor.clone();
        let worker_id = owner.worker_id.clone();
        let key = key.clone();
        let caller = self.caller.clone();
        let command = command.to_string();
        Ok(tokio::spawn(async move {
            let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
            let output = executor
                .invoke_external_tool(
                    &worker_id.agent_id,
                    fingerprint,
                    key,
                    ToolName::try_from("clock-race").unwrap(),
                    vec![command],
                    input,
                    InvocationContextStack::fresh(),
                    caller,
                    None,
                )
                .await?;
            Ok(output.result)
        }))
    }

    async fn start_held_tool(
        &self,
        owner: &Owner,
        key: &IdempotencyKey,
        server: &HeldCheckpointServer,
    ) -> anyhow::Result<ToolCall> {
        self.start_tool(
            owner,
            key,
            "nap-then-fetch",
            vec![
                ("nap_ms", SchemaValue::U32(0)),
                ("authority", SchemaValue::String(server.authority())),
                ("watchdog_ms", SchemaValue::U32(NO_WATCHDOG)),
            ],
        )
        .await
    }

    async fn trigger_held_method(
        &self,
        owner: &Owner,
        key: &IdempotencyKey,
        server: &HeldCheckpointServer,
    ) -> anyhow::Result<()> {
        self.executor
            .invoke_agent_with_key(
                &self.component,
                &owner.agent,
                key,
                "nap_then_fetch",
                data_value!(0u32, server.authority(), NO_WATCHDOG),
            )
            .await?;
        Ok(())
    }

    async fn await_held_method(
        &self,
        owner: &Owner,
        key: &IdempotencyKey,
        server: &HeldCheckpointServer,
    ) -> anyhow::Result<String> {
        within(
            COMPLETION_TIMEOUT,
            "the held method to complete",
            self.executor.invoke_and_await_typed_with_key::<String>(
                &self.component,
                &owner.agent,
                key,
                "nap_then_fetch",
                data_value!(0u32, server.authority(), NO_WATCHDOG),
            ),
        )
        .await?
    }

    async fn follow_up(&self, owner: &Owner, key: &IdempotencyKey) -> anyhow::Result<String> {
        within(
            COMPLETION_TIMEOUT,
            "follow_up to complete",
            self.executor.invoke_and_await_typed_with_key::<String>(
                &self.component,
                &owner.agent,
                key,
                "follow_up",
                data_value!(),
            ),
        )
        .await?
    }

    /// Waits until `count` invocations of `owner` are pending: accepted, not started.
    async fn wait_for_pending(&self, owner: &Owner, count: u64) -> anyhow::Result<()> {
        poll_until(
            ARRIVAL_TIMEOUT,
            PENDING_POLL_INTERVAL,
            format!("{count} pending invocations"),
            || async {
                let metadata = self.executor.get_worker_metadata(&owner.worker_id).await?;
                Ok(if metadata.pending_invocation_count >= count {
                    Ok(())
                } else {
                    Err(format!(
                        "found {} pending invocations",
                        metadata.pending_invocation_count
                    ))
                })
            },
        )
        .await
    }

    async fn oplog(&self, owner: &Owner) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        self.executor
            .get_oplog(&owner.worker_id, OplogIndex::INITIAL)
            .await
    }
}

async fn tool_string(call: ToolCall) -> anyhow::Result<String> {
    let output = within(COMPLETION_TIMEOUT, "the tool invocation to complete", call).await???;
    external_tool_string(output)
}

fn held_response() -> String {
    format!("200 {CHECKPOINT_RESPONSE}")
}

/// The started index and invocation ID of every external-tool invocation in `oplog`.
fn tool_starts(oplog: &[PublicOplogEntryWithIndex]) -> Vec<(OplogIndex, InvocationId)> {
    oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(started) => match &started.invocation {
                PublicAgentInvocation::ExternalTool(params) => {
                    Some((entry.oplog_index, params.invocation_id))
                }
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// Checks the settled history of an agent whose invocations overlap. `OplogShape` splits the
/// oplog at each `AgentInvocationStarted`, which holds only when invocations do not overlap, so
/// this check attributes each entry by position instead:
///
/// - no invocation has two `AgentInvocationFinished` entries;
/// - every `Start` has exactly one terminal (`End` or `Cancelled`);
/// - a `Start` that belongs to an invocation, through its invocation anchor or its parent
///   `Start`, and its terminal come before the boundary of that invocation. The boundary is the
///   last `AgentInvocationFinished`, `AgentInvocationFailed` or `AgentInvocationSettled` that
///   follows the invocation as the most recent `AgentInvocationStarted`.
fn assert_overlapping_history_settled(oplog: &[PublicOplogEntryWithIndex]) {
    let mut finished = BTreeSet::new();
    let mut current = None;
    let mut boundaries = BTreeMap::new();
    let mut roots = BTreeMap::new();
    let mut starts = BTreeMap::new();
    let mut terminals = BTreeMap::new();
    for entry in oplog {
        let index = entry.oplog_index;
        match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(_) => {
                current = Some(index);
                roots.insert(index, index);
            }
            PublicOplogEntry::AgentInvocationFinished(params) => {
                assert!(
                    finished.insert(params.invocation_id),
                    "duplicate Finished for {}",
                    params.invocation_id
                );
                boundaries.insert(current.expect("Finished has an invocation Start"), index);
            }
            PublicOplogEntry::AgentInvocationFailed(_) => {
                boundaries.insert(current.expect("Failed has an invocation Start"), index);
            }
            PublicOplogEntry::AgentInvocationSettled(_) => {
                boundaries.insert(current.expect("Settled has an invocation Start"), index);
            }
            PublicOplogEntry::Start(params) => {
                let root = params
                    .invocation_id
                    .and_then(|id| roots.get(&id.anchor).copied())
                    .or_else(|| {
                        params
                            .parent_start_index
                            .and_then(|parent| roots.get(&parent).copied())
                    });
                if let Some(root) = root {
                    roots.insert(index, root);
                }
                starts.insert(index, root);
            }
            PublicOplogEntry::End(params) => {
                assert!(
                    terminals.insert(params.start_index, index).is_none(),
                    "duplicate terminal for Start {}",
                    params.start_index
                );
            }
            PublicOplogEntry::Cancelled(params) => {
                assert!(
                    terminals.insert(params.start_index, index).is_none(),
                    "duplicate terminal for Start {}",
                    params.start_index
                );
            }
            _ => {}
        }
    }
    for (start, root) in starts {
        let terminal = terminals.get(&start);
        assert!(terminal.is_some(), "unexpected open Start at {start}");
        if let Some(boundary) = root.and_then(|root| boundaries.get(&root)) {
            assert!(
                start < *boundary,
                "positional Start {start} after invocation terminal {boundary}"
            );
            if let Some(terminal) = terminal {
                assert!(
                    *terminal < *boundary,
                    "terminal {terminal} for positional Start {start} after invocation terminal {boundary}"
                );
            }
        }
    }
}

/// Checks the terminal of each external-tool invocation: one `AgentInvocationFinished` and no
/// `AgentInvocationSettled`, and no entry of a tool's body after its terminal. The public oplog
/// links a tool's root entity `Start` to its invocation only by position, so the body check
/// counts: each tool has one body, and at each terminal at least as many bodies have ended as
/// tool invocations have finished.
fn assert_tool_terminals(oplog: &[PublicOplogEntryWithIndex]) {
    let mut terminals = Vec::new();
    for (_, invocation_id) in tool_starts(oplog) {
        let record = oplog.invocation(&invocation_id);
        let finished = record
            .terminals
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
            .map(|entry| entry.oplog_index)
            .collect::<Vec<_>>();
        let [finished] = finished.as_slice() else {
            panic!("tool invocation {invocation_id} has terminals at {finished:?}");
        };
        assert!(
            record.settled.is_empty(),
            "tool invocation {invocation_id} records its terminal after its work and writes no AgentInvocationSettled"
        );
        terminals.push(*finished);
    }
    let mut body_ends = BTreeMap::<OplogIndex, OplogIndex>::new();
    for entry in oplog {
        if let PublicOplogEntryAttribution::Entity(context) = &entry.attribution {
            let root = context.ancestors.first().unwrap_or(&context.invocation);
            if matches!(
                root.operation,
                Some(PublicEntityInvocationOperation::Tool(_))
            ) {
                let end = body_ends
                    .entry(root.start_index)
                    .or_insert(entry.oplog_index);
                *end = (*end).max(entry.oplog_index);
            }
        }
    }
    assert_eq!(
        body_ends.len(),
        terminals.len(),
        "each tool invocation has one body: {body_ends:?}"
    );
    terminals.sort();
    let mut ends = body_ends.into_values().collect::<Vec<_>>();
    ends.sort();
    for (finished, (count, terminal)) in ends.iter().zip(terminals.iter().enumerate()) {
        assert!(
            finished < terminal,
            "the terminal at {terminal} is the {}th tool terminal, but only bodies ending at {:?} precede it",
            count + 1,
            &ends[..count]
        );
    }
}

/// A tool invocation waits at its checkpoint; a method of the same agent starts and returns
/// first.
#[test]
#[timeout("180s")]
async fn a_method_returns_while_a_tool_invocation_waits(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let fixture = fixture(deps, &context, provider, None).await?;
    let owner = fixture.owner(CONCURRENT_OWNER, "method-first").await?;
    let mut server = HeldCheckpointServer::start().await?;

    let tool = fixture
        .start_held_tool(&owner, &IdempotencyKey::fresh(), &server)
        .await?;
    server.wait_for_arrivals(1, ARRIVAL_TIMEOUT).await?;
    let follow_up = fixture.follow_up(&owner, &IdempotencyKey::fresh()).await?;
    assert!(
        !tool.is_finished(),
        "the tool still waits at its checkpoint"
    );
    server.release();

    assert_eq!(follow_up, "settled");
    assert_eq!(tool_string(tool).await?, held_response());
    assert_eq!(server.arrival_count(), 1);
    assert_tool_terminals(&fixture.oplog(&owner).await?);
    Ok(())
}

/// Two tool invocations of one agent overlap, and the second one started finishes first.
#[test]
#[timeout("180s")]
async fn two_tool_invocations_of_one_agent_overlap(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let fixture = fixture(deps, &context, provider, None).await?;
    let owner = fixture.owner(CONCURRENT_OWNER, "two-tools").await?;
    let mut first_server = HeldCheckpointServer::start().await?;
    let mut second_server = HeldCheckpointServer::start().await?;

    let first = fixture
        .start_held_tool(&owner, &IdempotencyKey::fresh(), &first_server)
        .await?;
    first_server.wait_for_arrivals(1, ARRIVAL_TIMEOUT).await?;
    let second = fixture
        .start_held_tool(&owner, &IdempotencyKey::fresh(), &second_server)
        .await?;
    second_server.wait_for_arrivals(1, ARRIVAL_TIMEOUT).await?;
    second_server.release();
    assert_eq!(tool_string(second).await?, held_response());
    assert!(!first.is_finished(), "the first tool still waits");
    first_server.release();
    assert_eq!(tool_string(first).await?, held_response());

    let oplog = fixture.oplog(&owner).await?;
    let starts = tool_starts(&oplog);
    assert_eq!(starts.len(), 2);
    let finished_at = |id: InvocationId| {
        oplog
            .iter()
            .find(|entry| matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(params) if params.invocation_id == id))
            .map(|entry| entry.oplog_index)
            .expect("finished")
    };
    assert!(
        starts[1].0 < finished_at(starts[0].1)
            && finished_at(starts[1].1) < finished_at(starts[0].1),
        "the second tool starts while the first runs and finishes before it"
    );
    assert_tool_terminals(&oplog);
    Ok(())
}

/// The tool started second, while a method waits: its body's durable calls belong to the tool's
/// own invocation, not to the method the loop ran before it.
#[test]
#[timeout("180s")]
async fn a_tool_started_during_a_method_is_attributed_to_itself(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let fixture = fixture(deps, &context, provider, None).await?;
    let owner = fixture.owner(CONCURRENT_OWNER, "attribution").await?;
    let mut method_server = HeldCheckpointServer::start().await?;
    let mut tool_server = HeldCheckpointServer::start().await?;

    let method_key = IdempotencyKey::fresh();
    fixture
        .trigger_held_method(&owner, &method_key, &method_server)
        .await?;
    method_server.wait_for_arrivals(1, ARRIVAL_TIMEOUT).await?;
    let tool = fixture
        .start_held_tool(&owner, &IdempotencyKey::fresh(), &tool_server)
        .await?;
    tool_server.wait_for_arrivals(1, ARRIVAL_TIMEOUT).await?;
    tool_server.release();
    method_server.release();
    assert_eq!(tool_string(tool).await?, held_response());
    assert_eq!(
        fixture
            .await_held_method(&owner, &method_key, &method_server)
            .await?,
        held_response()
    );

    let oplog = fixture.oplog(&owner).await?;
    let [(tool_started, tool_invocation_id)] = tool_starts(&oplog)[..] else {
        panic!("one tool invocation expected");
    };
    let method_started = oplog
        .iter()
        .find(|entry| matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(started) if matches!(&started.invocation, PublicAgentInvocation::AgentMethodInvocation(_))))
        .expect("the method has an AgentInvocationStarted")
        .oplog_index;
    let [entity_start] = oplog
        .iter()
        .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Start(start) if start.function_name == "golem::entity::invoke"))
        .map(|entry| entry.oplog_index)
        .collect::<Vec<_>>()[..]
    else {
        panic!("the tool body has one entity Start");
    };
    let tool_finished = oplog
        .iter()
        .find(|entry| matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(params) if params.invocation_id == tool_invocation_id))
        .expect("the tool invocation has a terminal")
        .oplog_index;
    assert!(
        tool_started < entity_start && entity_start < tool_finished,
        "the entity Start at {entity_start} lies inside the tool invocation {tool_started}..{tool_finished}"
    );

    // The tool body's entries carry the tool's entity attribution, and the method's host calls
    // keep the agent attribution and the method's invocation id.
    let mut body_entries = 0;
    for entry in &oplog {
        let anchor = match &entry.entry {
            PublicOplogEntry::Start(start) => start.invocation_id.map(|id| id.anchor),
            _ => None,
        };
        match &entry.attribution {
            PublicOplogEntryAttribution::Entity(context) => {
                body_entries += 1;
                assert_eq!(context.invocation.entity.name, "clock-race");
                assert_eq!(context.invocation.start_index, entity_start);
                assert_ne!(anchor, Some(method_started), "entry {}", entry.oplog_index);
            }
            PublicOplogEntryAttribution::Agent(_) => {
                assert_ne!(anchor, Some(tool_started), "entry {}", entry.oplog_index);
                if entry.oplog_index > method_started && anchor.is_some() {
                    assert_eq!(anchor, Some(method_started), "entry {}", entry.oplog_index);
                }
            }
        }
    }
    assert!(body_entries > 1, "the tool body records its own entries");
    Ok(())
}

/// A real restart while a tool invocation and a method both wait: replay hands both over, each
/// resends its GET once and finishes once.
#[test]
#[timeout("240s")]
async fn a_tool_and_a_method_in_flight_survive_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let fixture = fixture(deps, &context, provider, None).await?;
    let owner = fixture.owner(CONCURRENT_OWNER, "restart").await?;
    let mut method_server = HeldCheckpointServer::start().await?;
    let mut tool_server = HeldCheckpointServer::start().await?;

    let (method_key, tool_key) = (IdempotencyKey::fresh(), IdempotencyKey::fresh());
    let tool = fixture
        .start_held_tool(&owner, &tool_key, &tool_server)
        .await?;
    tool_server.wait_for_arrivals(1, ARRIVAL_TIMEOUT).await?;
    fixture
        .trigger_held_method(&owner, &method_key, &method_server)
        .await?;
    method_server.wait_for_arrivals(1, ARRIVAL_TIMEOUT).await?;
    fixture
        .executor
        .commit_oplog(&owner.worker_id.agent_id)
        .await?;

    fixture.executor.simulated_crash(&owner.worker_id).await?;
    tool_server.wait_for_arrivals(2, ARRIVAL_TIMEOUT).await?;
    method_server.wait_for_arrivals(2, ARRIVAL_TIMEOUT).await?;
    method_server.release();
    tool_server.release();
    tool.abort();

    let tool_again = fixture
        .start_held_tool(&owner, &tool_key, &tool_server)
        .await?;
    assert_eq!(tool_string(tool_again).await?, held_response());
    assert_eq!(
        fixture
            .await_held_method(&owner, &method_key, &method_server)
            .await?,
        held_response()
    );
    assert_eq!(
        tool_server.arrival_count(),
        2,
        "one resend of the tool's GET"
    );
    assert_eq!(
        method_server.arrival_count(),
        2,
        "one resend of the method's GET"
    );

    fixture.executor.simulated_crash(&owner.worker_id).await?;
    assert_eq!(
        fixture.follow_up(&owner, &IdempotencyKey::fresh()).await?,
        "settled"
    );
    assert_eq!(
        tool_server.arrival_count(),
        2,
        "completed replay sends nothing"
    );
    assert_eq!(
        method_server.arrival_count(),
        2,
        "completed replay sends nothing"
    );
    let oplog = fixture.oplog(&owner).await?;
    assert_overlapping_history_settled(&oplog);
    assert_tool_terminals(&oplog);
    Ok(())
}

/// A tool that fails while a method waits fails only its own invocation.
#[test]
#[timeout("180s")]
async fn a_failing_tool_fails_only_its_own_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let fixture = fixture(deps, &context, provider, None).await?;
    let owner = fixture.owner(CONCURRENT_OWNER, "failing-tool").await?;
    let mut method_server = HeldCheckpointServer::start().await?;

    let method_key = IdempotencyKey::fresh();
    fixture
        .trigger_held_method(&owner, &method_key, &method_server)
        .await?;
    method_server.wait_for_arrivals(1, ARRIVAL_TIMEOUT).await?;
    let failing = fixture
        .start_tool(
            &owner,
            &IdempotencyKey::fresh(),
            "fail",
            vec![("message", SchemaValue::String("expected".to_string()))],
        )
        .await?;
    let failed = within(COMPLETION_TIMEOUT, "the failing tool to complete", failing).await??;
    match failed {
        Ok(AgentInvocationResult::ExternalTool { result: Err(_) }) => {}
        other => panic!("the failing tool must end with its tool error, got {other:?}"),
    }
    method_server.release();
    assert_eq!(
        fixture
            .await_held_method(&owner, &method_key, &method_server)
            .await?,
        held_response()
    );
    assert_ne!(
        fixture
            .executor
            .get_worker_metadata(&owner.worker_id)
            .await?
            .status,
        AgentStatus::Failed
    );
    Ok(())
}

/// Two overlapping tool invocations hosted by one agent write and read one of its files; after a
/// real restart each reads what it read live.
#[test]
#[timeout("240s")]
async fn overlapping_hosted_tools_share_the_agents_files_across_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let fixture = fixture(deps, &context, provider, None).await?;
    let owner = fixture.owner(CONCURRENT_OWNER, "shared-file").await?;
    let mut first_server = HeldCheckpointServer::start().await?;
    let mut second_server = HeldCheckpointServer::start().await?;

    let (first_key, second_key) = (IdempotencyKey::fresh(), IdempotencyKey::fresh());
    let first = write_fetch_read(&fixture, &owner, &first_key, "first", &first_server).await?;
    first_server.wait_for_arrivals(1, ARRIVAL_TIMEOUT).await?;
    let second = write_fetch_read(&fixture, &owner, &second_key, "second", &second_server).await?;
    second_server.wait_for_arrivals(1, ARRIVAL_TIMEOUT).await?;
    first_server.release();
    second_server.release();
    assert_eq!(
        tool_string(first).await?,
        "second",
        "the first tool reads the second one's write"
    );
    assert_eq!(tool_string(second).await?, "second");

    fixture.executor.simulated_crash(&owner.worker_id).await?;
    assert_eq!(
        fixture.follow_up(&owner, &IdempotencyKey::fresh()).await?,
        "settled"
    );
    assert_eq!(
        tool_string(write_fetch_read(&fixture, &owner, &first_key, "first", &first_server).await?)
            .await?,
        "second",
        "after replay the recorded result of the first tool is unchanged"
    );
    assert_eq!(first_server.arrival_count(), 1);
    assert_eq!(second_server.arrival_count(), 1);
    assert_overlapping_history_settled(&fixture.oplog(&owner).await?);
    Ok(())
}

async fn write_fetch_read(
    fixture: &Fixture,
    owner: &Owner,
    key: &IdempotencyKey,
    contents: &str,
    server: &HeldCheckpointServer,
) -> anyhow::Result<ToolCall> {
    fixture
        .start_tool(
            owner,
            key,
            "write-fetch-read",
            vec![
                ("path", SchemaValue::String("/shared.txt".to_string())),
                ("contents", SchemaValue::String(contents.to_string())),
                ("authority", SchemaValue::String(server.authority())),
            ],
        )
        .await
}

/// On a serial agent a method waits until the tool invocation ended.
#[test]
#[timeout("180s")]
async fn on_a_serial_agent_a_method_waits_for_the_tool_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let fixture = fixture(deps, &context, provider, None).await?;
    let owner = fixture.owner(SERIAL_OWNER, "serial").await?;
    held_tool_keeps_a_method_pending(&fixture, &owner).await
}

/// With a running bound of one, a tool invocation holds the slot and a method stays pending.
#[test]
#[timeout("180s")]
async fn a_tool_invocation_counts_against_the_running_bound(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let fixture = fixture(deps, &context, provider, NonZeroUsize::new(1)).await?;
    let owner = fixture.owner(CONCURRENT_OWNER, "bound").await?;
    held_tool_keeps_a_method_pending(&fixture, &owner).await
}

async fn held_tool_keeps_a_method_pending(fixture: &Fixture, owner: &Owner) -> anyhow::Result<()> {
    let mut server = HeldCheckpointServer::start().await?;
    let tool = fixture
        .start_held_tool(owner, &IdempotencyKey::fresh(), &server)
        .await?;
    server.wait_for_arrivals(1, ARRIVAL_TIMEOUT).await?;
    let follow_up_key = IdempotencyKey::fresh();
    fixture
        .executor
        .invoke_agent_with_key(
            &fixture.component,
            &owner.agent,
            &follow_up_key,
            "follow_up",
            data_value!(),
        )
        .await?;
    fixture.wait_for_pending(owner, 1).await?;
    let follow_up_started = |oplog: &[PublicOplogEntryWithIndex]| {
        oplog.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::AgentInvocationStarted(started)
                if matches!(&started.invocation, PublicAgentInvocation::AgentMethodInvocation(params) if params.method_name == "follow_up")))
    };
    assert!(
        !follow_up_started(&fixture.oplog(owner).await?),
        "the method stays pending while the tool runs"
    );

    server.release();
    assert_eq!(tool_string(tool).await?, held_response());
    assert_eq!(fixture.follow_up(owner, &follow_up_key).await?, "settled");
    let oplog = fixture.oplog(owner).await?;
    let [(_, tool_id)] = tool_starts(&oplog)[..] else {
        panic!("one tool invocation expected");
    };
    let tool_finished = oplog
        .iter()
        .position(|entry| matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(params) if params.invocation_id == tool_id))
        .expect("the tool finished");
    assert!(
        !follow_up_started(&oplog[..tool_finished]),
        "the method starts only after the tool's terminal"
    );
    Ok(())
}

/// A tool invocation streams stdout while a method of the same agent waits. A restart in the
/// middle of the stream replays both: the client resumes the tool's session at its stdout
/// cursor and gets only the bytes after it, and each invocation finishes once.
#[test]
#[timeout("180s")]
async fn a_streaming_tool_and_a_method_survive_a_restart_mid_stream(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::worker::{
        InvocationRequest, ResumeAttach, ResumeOperation, StreamCursor, invocation_request,
        invocation_response,
    };
    use golem_common::model::durable_stream::StreamTerminalRecord;

    let context = TestContext::new(last_unique_id);
    let fixture = fixture(deps, &context, provider, None).await?;
    let owner = fixture.owner(CONCURRENT_OWNER, "mid-stream").await?;
    let mut method_server = HeldCheckpointServer::start().await?;

    // The tool writes its marker, then waits for its stdin to end.
    let ExternalToolSession {
        sender,
        mut responses,
        accepted,
    } = start_external_run_of(
        &fixture.executor,
        &context,
        &owner.worker_id.agent_id,
        "streaming",
        "stdin-or-clock",
    )
    .await?;
    let mut stdout = Vec::new();
    let mut cursor = None;
    within(
        COMPLETION_TIMEOUT,
        "the marker on the tool's stdout",
        async {
            while stdout.len() < RUN_MARKER.len() {
                match responses.message().await?.map(|response| response.response) {
                    Some(Some(invocation_response::Response::OutputItem(item))) => {
                        cursor = Some(StreamCursor {
                            stream_id: item.durable_stream_id,
                            last_observed_offset: Some(item.durable_offset),
                        });
                        stdout.extend(item.packed_u8);
                    }
                    other => anyhow::bail!("expected the marker on stdout, got {other:?}"),
                }
            }
            Ok::<_, anyhow::Error>(())
        },
    )
    .await??;
    assert_eq!(stdout, RUN_MARKER);
    let method_key = IdempotencyKey::fresh();
    fixture
        .trigger_held_method(&owner, &method_key, &method_server)
        .await?;
    method_server.wait_for_arrivals(1, ARRIVAL_TIMEOUT).await?;
    fixture
        .executor
        .commit_oplog(&owner.worker_id.agent_id)
        .await?;

    fixture.executor.simulated_crash(&owner.worker_id).await?;
    drop(sender);
    drop(responses);
    method_server.wait_for_arrivals(2, ARRIVAL_TIMEOUT).await?;

    // The crash detached the client; it resumes the tool's session after the bytes it observed.
    let (sender, receiver) = tokio::sync::mpsc::channel(8);
    sender
        .send(InvocationRequest {
            request: Some(invocation_request::Request::ResumeAttach(ResumeAttach {
                idempotency_key: accepted.idempotency_key,
                agent_id: accepted.agent_id,
                environment_id: Some(context.default_environment_id.into()),
                attachment_id: accepted.attachment_id,
                attempt_id: Some(uuid::Uuid::new_v4().into()),
                expected_callee_fingerprint: accepted.callee_fingerprint,
                expected_epoch: accepted.epoch,
                operation: ResumeOperation::Resume as i32,
                cursors: vec![cursor.expect("the marker's stdout cursor")],
                auth_ctx: Some(fixture.executor.auth_ctx().into()),
                caller: Some(callers::account(context.account_id).into()),
            })),
        })
        .await?;
    let mut responses = fixture
        .executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let response = responses.message().await?.expect("resume acceptance");
    let Some(invocation_response::Response::Accepted(resumed)) = response.response else {
        anyhow::bail!("the resume was not accepted: {response:?}");
    };
    assert_eq!(resumed.epoch, accepted.epoch + 1);

    method_server.release();
    assert_eq!(
        fixture
            .await_held_method(&owner, &method_key, &method_server)
            .await?,
        held_response(),
        "the method returns while the tool still waits on its stdin"
    );
    sender
        .send(stdin_close_request(&resumed, StdinClose::End))
        .await?;
    assert_eq!(
        stdout_of_a_successful_run(&mut responses, "the end of the tool after the resume").await?,
        b"stdin-eof",
        "the resume delivers only the bytes after the cursor"
    );
    drop(sender);
    drop(responses);

    let stream_terminals = |oplog: &[PublicOplogEntryWithIndex]| -> anyhow::Result<usize> {
        let mut count = 0;
        for entry in oplog {
            if let PublicOplogEntry::StreamTerminal(params) = &entry.entry {
                StreamTerminalRecord::from_value(params.record.value())
                    .map_err(anyhow::Error::msg)?;
                count += 1;
            }
        }
        Ok(count)
    };
    let terminals_before = stream_terminals(&fixture.oplog(&owner).await?)?;
    fixture.executor.simulated_crash(&owner.worker_id).await?;
    assert_eq!(
        fixture.follow_up(&owner, &IdempotencyKey::fresh()).await?,
        "settled"
    );
    assert_eq!(
        method_server.arrival_count(),
        2,
        "completed replay sends nothing"
    );
    let oplog = fixture.oplog(&owner).await?;
    assert_eq!(
        stream_terminals(&oplog)?,
        terminals_before,
        "completed replay records no second stream terminal"
    );
    assert_eq!(tool_starts(&oplog).len(), 1, "the tool started once");
    assert_overlapping_history_settled(&oplog);
    assert_tool_terminals(&oplog);
    Ok(())
}

/// An interrupt stops a tool invocation and a method that both wait. Resuming the agent runs
/// both again from the oplog, and each completes once.
#[test]
#[timeout("180s")]
async fn a_tool_and_a_method_in_flight_resume_after_an_interrupt(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let fixture = fixture(deps, &context, provider, None).await?;
    let owner = fixture.owner(CONCURRENT_OWNER, "interrupt").await?;
    let mut method_server = HeldCheckpointServer::start().await?;
    let mut tool_server = HeldCheckpointServer::start().await?;

    let (method_key, tool_key) = (IdempotencyKey::fresh(), IdempotencyKey::fresh());
    let tool = fixture
        .start_held_tool(&owner, &tool_key, &tool_server)
        .await?;
    tool_server.wait_for_arrivals(1, ARRIVAL_TIMEOUT).await?;
    fixture
        .trigger_held_method(&owner, &method_key, &method_server)
        .await?;
    method_server.wait_for_arrivals(1, ARRIVAL_TIMEOUT).await?;

    within(
        ARRIVAL_TIMEOUT,
        "the interrupt to complete",
        fixture.executor.interrupt(&owner.worker_id),
    )
    .await??;
    let interrupted = within(
        COMPLETION_TIMEOUT,
        "the tool invocation to end after the interrupt",
        tool,
    )
    .await??;
    assert!(
        interrupted.is_err(),
        "the interrupt stops the tool invocation, got {interrupted:?}"
    );

    fixture.executor.resume(&owner.worker_id, false).await?;
    tool_server.wait_for_arrivals(2, ARRIVAL_TIMEOUT).await?;
    method_server.wait_for_arrivals(2, ARRIVAL_TIMEOUT).await?;
    tool_server.release();
    method_server.release();
    let tool_again = fixture
        .start_held_tool(&owner, &tool_key, &tool_server)
        .await?;
    assert_eq!(tool_string(tool_again).await?, held_response());
    assert_eq!(
        fixture
            .await_held_method(&owner, &method_key, &method_server)
            .await?,
        held_response()
    );
    assert_eq!(
        tool_server.arrival_count(),
        2,
        "one resend of the tool's GET"
    );
    assert_eq!(
        method_server.arrival_count(),
        2,
        "one resend of the method's GET"
    );
    let oplog = fixture.oplog(&owner).await?;
    assert_overlapping_history_settled(&oplog);
    assert_tool_terminals(&oplog);
    Ok(())
}
