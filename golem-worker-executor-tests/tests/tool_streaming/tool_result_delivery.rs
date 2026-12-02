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

//! A tool result is an async guest event. The guest receives it only at a blocked wait, and the
//! oplog records that boundary, so a rebuild releases the result at the same point.

use super::support::{
    CALLER_AGENT_TYPE, ENTITY_INVOKE_FN, RESTART_CALL_TIMEOUT, RedactionEvidence,
    RustProviderFixture, StreamEvidence, assert_evidence, assert_no_error_entries,
    extracted_metadata, replay_probe, rust_provider_deployment,
};
use super::*;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::card::{CardId, parse_polymorphic_permission};
use golem_common::model::component::ComponentDto;
use golem_common::model::durable_stream::{StreamItemsPayload, StreamItemsRecord};
use golem_common::schema::tool::Tool;
use golem_test_framework::dsl::poll_until;
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::active_agents::ActiveAgent;
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use golem_worker_executor::services::resource_limits::AtomicResourceEntry;
use golem_worker_executor_test_utils::{
    EntityReconstructionBodyGateHandle, SharedResourceLimits, Teardown, TestWorkerCtx,
};
use prost::Message;
use test_r::test;
use tokio::sync::mpsc::UnboundedReceiver;

/// The host function that creates a promise; only the guest tail after the tool call calls it.
const CREATE_PROMISE_FN: &str = "golem::api::create_promise";

/// The suffix of the timer import that the guest tails enter.
const WAIT_FOR_SUFFIX: &str = "monotonic-clock::wait-for";

/// The suffix of the HTTP import that the HTTP probe issues before it returns.
const HTTP_SEND_SUFFIX: &str = "http::client::send";

/// What the executor reports when a tool guest returns a payload that does not decode.
const INVALID_RESULT_PAYLOAD: &str = "tool guest returned an invalid result payload";

/// How long the executor lets the tail work of a returned tool settle.
const TAIL_WORK_SETTLE_TIMEOUT: Duration = Duration::from_millis(500);

/// How long the test holds the real authority boundary while the raw export issues its import
/// and returns. This is a validation pause, not padding in the guest fixture.
const AUTHORITY_VALIDATION_PAUSE: Duration = Duration::from_millis(100);

/// How long the test waits for the executor to dispose of the returned Store.
const DISPOSAL_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the test waits between two oplog reads while the producer publishes its first tool
/// result.
const PRODUCER_POLL_INTERVAL: Duration = Duration::from_millis(10);

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn malformed_raw_tool_return_does_not_resume_guest_tail(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    raw_tool_return_boundary(
        last_unique_id,
        deps,
        provider,
        caller,
        RawReturnBoundary::Clock,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn raw_tool_return_records_http_admission_without_dispatch_when_allowed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    raw_tool_return_boundary(
        last_unique_id,
        deps,
        provider,
        caller,
        RawReturnBoundary::Http { denied: false },
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn raw_tool_return_records_http_admission_without_dispatch_when_denied(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    raw_tool_return_boundary(
        last_unique_id,
        deps,
        provider,
        caller,
        RawReturnBoundary::Http { denied: true },
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn raw_tool_return_preserves_a_held_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    raw_tool_return_boundary(
        last_unique_id,
        deps,
        provider,
        caller,
        RawReturnBoundary::HeldStart { shutdown: false },
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn raw_tool_return_preserves_a_held_start_across_shutdown(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    raw_tool_return_boundary(
        last_unique_id,
        deps,
        provider,
        caller,
        RawReturnBoundary::HeldStart { shutdown: true },
    )
    .await
}

enum RawReturnBoundary {
    Clock,
    Http { denied: bool },
    HeldStart { shutdown: bool },
}

impl RawReturnBoundary {
    fn http(&self) -> bool {
        matches!(self, RawReturnBoundary::Http { .. })
    }

    fn denied(&self) -> bool {
        matches!(self, RawReturnBoundary::Http { denied: true })
    }

    fn held_start(&self) -> bool {
        matches!(self, RawReturnBoundary::HeldStart { .. })
    }

    fn shutdown(&self) -> bool {
        matches!(self, RawReturnBoundary::HeldStart { shutdown: true })
    }

    /// The commands of `return-boundary-probe` that the scenario runs, each on its own agent.
    fn commands(&self) -> &'static [&'static str] {
        if self.held_start() {
            &["unpadded"]
        } else if self.http() {
            &["pending-http"]
        } else {
            &["valid", "malformed", "unpadded"]
        }
    }
}

/// An executor with the Rust provider's tools bound to the caller, at most 7 HTTP calls, no
/// retries and no snapshots, and an HTTP server that counts the requests that reach it.
struct RawReturnOwner {
    context: TestContext,
    executor: TestWorkerExecutor,
    caller_component: ComponentDto,
    /// The `return-boundary-probe` tool.
    definition: Tool,
    limits: Arc<AtomicResourceEntry>,
    requests: Arc<AtomicUsize>,
    /// The authority of the HTTP server, which the HTTP probe calls.
    authority: String,
    _server: LocalHttpServer,
}

impl RawReturnOwner {
    /// When `denied`, the caller's agents may not connect to the network.
    async fn start(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        provider: &PrecompiledComponent,
        caller: &PrecompiledComponent,
        denied: bool,
    ) -> anyhow::Result<Self> {
        let requests = Arc::new(AtomicUsize::new(0));
        let observed = requests.clone();
        let server = LocalHttpServer::serve(Router::new().route(
            "/checkpoint",
            get(move || async move {
                observed.fetch_add(1, Ordering::SeqCst);
                "unexpected request"
            }),
        ))
        .await?;
        let authority = format!("127.0.0.1:{}", server.port());
        let context = TestContext::new(last_unique_id);
        let environment = Arc::new(TestEnvironmentStateService::default());
        let limits = Arc::new(AtomicResourceEntry::new_with_all_limits(
            u64::MAX,
            usize::MAX,
            usize::MAX,
            u64::MAX,
            u64::MAX,
            u64::MAX,
            7,
            u64::MAX,
            AtomicResourceEntry::UNLIMITED_CONCURRENT_AGENTS,
            AtomicResourceEntry::UNLIMITED_OPLOG_WRITES_PER_SECOND,
        ));
        let overrides = TestExecutorOverrides {
            environment_state_service: Some(environment.clone()),
            resource_limits: Some(Arc::new(SharedResourceLimits(limits.clone()))),
            configure: Some(Arc::new(|config| {
                // Observe one returned Store, not a later incomplete-reconstruction attempt.
                config.retry.max_attempts = 0;
                config.oplog.default_snapshotting = SnapshotPolicy::Disabled;
            })),
            ..Default::default()
        };
        let executor = start_with_overrides(deps, &context, overrides).await?;
        let provider_component = executor
            .component_dep(&context.default_environment_id, provider)
            .store()
            .await?;
        let caller_component =
            executor
                .component_dep(&context.default_environment_id, caller)
                .update_agent_provision_config(CALLER_AGENT_TYPE, |config| {
                    if denied {
                        config.initial_permissions.lower_bound.negative.push(
                            parse_polymorphic_permission("network() @ * : connect : *").unwrap(),
                        );
                    }
                })
                .store()
                .await?;
        let metadata = extracted_metadata(deps, &provider.wasm_name).await?;
        let definition = metadata
            .tools
            .iter()
            .find(|tool| {
                tool.commands
                    .nodes
                    .first()
                    .is_some_and(|root| root.name == "return-boundary-probe")
            })
            .expect("raw return probe is exported")
            .clone();
        environment.set_tool_deployment(
            context.default_environment_id,
            caller_component.id,
            caller_component.revision,
            Some(
                rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
                    .bound_to(CALLER_AGENT_TYPE)
                    .build(),
            ),
        );
        Ok(Self {
            context,
            executor,
            caller_component,
            definition,
            limits,
            requests,
            authority,
            _server: server,
        })
    }
}

/// One probe command on its own agent, after the tool invocation returned. The gate and the
/// active agent stay held until the scenario of the command ends.
struct ProbeRun {
    command: &'static str,
    agent: ParsedAgentKey,
    worker: OwnedAgentId,
    disposals: UnboundedReceiver<OplogIndex>,
    _body_gate: Option<EntityReconstructionBodyGateHandle>,
    _active_agent: Arc<ActiveAgent<TestWorkerCtx>>,
}

async fn raw_tool_return_boundary(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    boundary: RawReturnBoundary,
) -> anyhow::Result<()> {
    let owner =
        RawReturnOwner::start(last_unique_id, deps, provider, caller, boundary.denied()).await?;
    for &command in boundary.commands() {
        let run = invoke_probe(&owner, &boundary, command).await?;
        if command == "unpadded" || boundary.http() {
            return the_reconstruction_claims_the_original_start(owner, &boundary, run).await;
        }
        the_returned_store_is_disposed(&owner, run).await?;
    }
    Ok(())
}

/// Invokes `return-boundary-probe <command>` on a fresh agent and checks its result. For the
/// HTTP probe, the test holds the entity body until a card revocation is queued and checks that
/// the import is neither charged nor dispatched while the authority is held. For the held
/// Start, the test holds the timer `Start` and checks that the tool parent has no `End`, then
/// shuts the executor down when the scenario says so.
async fn invoke_probe(
    owner: &RawReturnOwner,
    boundary: &RawReturnBoundary,
    command: &'static str,
) -> anyhow::Result<ProbeRun> {
    let executor = &owner.executor;
    let http = boundary.http();
    let shutdown = boundary.shutdown();
    let agent = agent_key!(CALLER_AGENT_TYPE, format!("raw-return-{command}"));
    let worker = executor
        .start_agent(&owner.caller_component.id, agent.clone())
        .await?;
    let fingerprint = executor.get_worker_metadata(&worker).await?.fingerprint;
    let disposals = executor.probe_entity_store_disposal(&worker.agent_id);
    let path = vec![command.to_string()];
    let index = owner
        .definition
        .command_index_by_path(&path)
        .expect("probe command");
    let schema = owner.definition.canonical_input_record_schema(index)?;
    let mut body_gate = http.then(|| executor.gate_next_entity_body_start(&worker.agent_id));
    let mut start_gate = if boundary.held_start() {
        Some(
            executor
                .gate_after_next_append(&worker.agent_id, |entry| {
                    matches!(entry, OplogEntry::Start { function_name, .. }
                        if function_name.to_string().ends_with(WAIT_FOR_SUFFIX))
                })
                .await,
        )
    } else {
        None
    };
    let active_agent = executor
        .active_agent(&worker)
        .await
        .expect("the probe owner is resident");
    let held_authority = async {
        if let Some(gate) = &mut body_gate {
            gate.entered().await;
            let mut append = executor
                .gate_after_next_append(&worker.agent_id, |entry| {
                    matches!(entry, OplogEntry::CardEventQueued { .. })
                })
                .await;
            let primary = active_agent.primary();
            let revocation = primary.queue_card_revocation(CardId::new());
            let release = async {
                append.entered().await;
                gate.release();
                tokio::time::sleep(AUTHORITY_VALIDATION_PAUSE).await;
                assert_eq!(owner.limits.remaining_http_calls(), 7);
                assert_eq!(owner.requests.load(Ordering::SeqCst), 0);
                drop(append);
            };
            let (revoked, ()) = tokio::join!(revocation, release);
            revoked?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let held_start = async {
        if let Some(gate) = &mut start_gate {
            gate.entered().await;
            let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            let parent = entries
                .starts_of(ENTITY_INVOKE_FN)
                .first()
                .map(|entry| entry.oplog_index)
                .expect("the tool parent must precede its import");
            assert!(
                entries.call(parent).ends.is_empty(),
                "a held Start receipt must prevent parent completion"
            );
            if shutdown {
                gate.abort();
                executor.shutdown_and_wait_for_invocation_loops().await?;
            }
        }
        drop(start_gate.take());
        Ok::<_, anyhow::Error>(())
    };
    let invocation = within(
        CALL_TIMEOUT,
        format!("return-boundary-probe {command}"),
        executor.invoke_external_tool(
            &worker.agent_id,
            fingerprint,
            IdempotencyKey::fresh(),
            ToolName::try_from("return-boundary-probe").unwrap(),
            path,
            TypedSchemaValue::new(
                schema,
                SchemaValue::Record {
                    fields: if http {
                        vec![SchemaValue::String(owner.authority.clone())]
                    } else {
                        vec![]
                    },
                },
            ),
            InvocationContextStack::fresh(),
            callers::account(owner.context.account_id),
            None,
        ),
    );
    let (result, (), ()) = tokio::try_join!(invocation, held_authority, held_start)?;
    if shutdown {
        assert!(
            result.is_err(),
            "shutdown must not publish a successful tool result"
        );
    } else if command != "malformed" {
        let AgentInvocationResult::ExternalTool { result: Ok(result) } = result?.result else {
            panic!("valid raw return must succeed");
        };
        assert_eq!(
            result.result.unwrap().value(),
            &SchemaValue::String("raw-return-control".into())
        );
    } else {
        let error = result.expect_err("host decoding must reject the raw payload");
        // `sidecar.rs` builds this failure as a runtime error after the guest tasks exit, and
        // as a guest trap, which reaches the caller as a failed invocation, at the root return.
        assert!(
            matches!(
                &error,
                WorkerExecutorError::Runtime { details }
                    if details.contains(INVALID_RESULT_PAYLOAD)
            ) || matches!(
                &error,
                WorkerExecutorError::InvocationFailed { error, .. }
                    if format!("{error:?}").contains(INVALID_RESULT_PAYLOAD)
            ),
            "host decoding must reject the raw payload: {error:?}"
        );
    }
    Ok(ProbeRun {
        command,
        agent,
        worker,
        disposals,
        _body_gate: body_gate,
        _active_agent: active_agent,
    })
}

/// The import issued immediately before the return has one `Start` and no dispatched effect,
/// and a reconstruction on a new executor claims that `Start` without a terminal, an error, a
/// dispatch or a second admission charge.
async fn the_reconstruction_claims_the_original_start(
    mut owner: RawReturnOwner,
    boundary: &RawReturnBoundary,
    run: ProbeRun,
) -> anyhow::Result<()> {
    let http = boundary.http();
    let denied = boundary.denied();
    let before = owner
        .executor
        .get_oplog(&run.worker, OplogIndex::INITIAL)
        .await?;
    let function = if http {
        HTTP_SEND_SUFFIX
    } else {
        WAIT_FOR_SUFFIX
    };
    let starts = before
        .iter()
        .filter_map(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(start)
            if start.function_name.ends_with(function))
            .then_some(entry.oplog_index)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        starts.len(),
        1,
        "the import issued immediately before return must have a Start: {function}"
    );
    assert_eq!(
        owner.requests.load(Ordering::SeqCst),
        0,
        "admission must not dispatch the HTTP effect after return"
    );
    if http {
        assert!(
            before.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::Start(start) if start.function_name.ends_with(function)
                && start.denial.is_some() == denied)),
            "the Start must retain the permission decision"
        );
        assert_eq!(
            owner.limits.remaining_http_calls(),
            if denied { 7 } else { 6 },
            "only authorized admission charges an HTTP call"
        );
    }
    assert!(
        before.starts_of(CREATE_PROMISE_FN).is_empty(),
        "the guest tail must not execute"
    );

    owner.executor = owner.executor.restart(Teardown::Shutdown).await?;
    let replacement = &owner.executor;
    let replayed = replay_probe(replacement, &owner.caller_component, &run.agent).await?;
    assert_eq!(replayed, "replayed");
    let replayed = replacement
        .get_oplog(&run.worker, OplogIndex::INITIAL)
        .await?;
    let replayed_starts = replayed
        .iter()
        .filter_map(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(start)
            if start.function_name.ends_with(function))
            .then_some(entry.oplog_index)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        replayed_starts, starts,
        "reconstruction must claim the original Start"
    );
    if !http {
        assert!(
            starts
                .iter()
                .all(|start| replayed.call(*start).terminal_count() == 0),
            "reconstruction must not manufacture a terminal for the pending timer"
        );
    }
    assert_no_error_entries(
        &replayed,
        "the reconstructed history (completed reconstruction must preserve the unpadded import)",
    );
    assert_eq!(
        owner.requests.load(Ordering::SeqCst),
        0,
        "completed replay must not dispatch the HTTP effect"
    );
    if http {
        assert_eq!(
            owner.limits.remaining_http_calls(),
            if denied { 7 } else { 6 },
            "replay must not charge admission twice"
        );
    }
    Ok(())
}

/// Disposal drops the Store-bound timer and the only guest that could resume its tail: the
/// returned Store is destroyed while the executor lives, its timer stays incomplete, and the
/// guest tail does not resume.
async fn the_returned_store_is_disposed(
    owner: &RawReturnOwner,
    mut run: ProbeRun,
) -> anyhow::Result<()> {
    let command = run.command;
    let disposed = within(
        DISPOSAL_TIMEOUT,
        format!("the disposal of the returned Store: {command}"),
        run.disposals.recv(),
    )
    .await?;
    let entries = owner
        .executor
        .get_oplog(&run.worker, OplogIndex::INITIAL)
        .await?;
    let entity_starts: Vec<_> = entries
        .starts_of(ENTITY_INVOKE_FN)
        .into_iter()
        .map(|entry| entry.oplog_index)
        .collect();
    assert_eq!(entity_starts.len(), 1);
    assert_eq!(
        disposed,
        Some(entity_starts[0]),
        "the returned Store must be destroyed while the executor remains alive: {command}"
    );
    let timers: Vec<_> = entries
        .iter()
        .filter_map(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(start) if start.function_name.ends_with(WAIT_FOR_SUFFIX))
                .then_some(entry.oplog_index)
        })
        .collect();
    assert_eq!(
        timers.len(),
        1,
        "the pending tail must have started: {command}"
    );
    assert_eq!(
        entries.call(timers[0]).terminal_count(),
        0,
        "the returned timer must remain incomplete: {command}"
    );
    assert!(
        entries.starts_of(CREATE_PROMISE_FN).is_empty(),
        "the pending guest tail must not resume after raw return: {command}"
    );
    Ok(())
}

fn recorded_string_items(entries: &[PublicOplogEntryWithIndex]) -> anyhow::Result<Vec<String>> {
    let mut items = Vec::new();
    for entry in entries {
        if let PublicOplogEntry::StreamItems(params) = &entry.entry {
            let record =
                StreamItemsRecord::from_value(params.record.value()).map_err(anyhow::Error::msg)?;
            if let StreamItemsPayload::Values(values) = record.payload {
                for encoded in values {
                    let value = golem_schema::proto::golem::schema::SchemaValue::decode(
                        encoded.as_slice(),
                    )?;
                    if let Some(
                        golem_schema::proto::golem::schema::schema_value::Value::StringValue(value),
                    ) = value.value
                    {
                        items.push(value);
                    }
                }
            }
        }
    }
    Ok(items)
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn tool_return_stops_guest_tails_and_reconstructs_incomplete_imports(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::configured(|config| {
            config.oplog.default_snapshotting = SnapshotPolicy::Disabled;
            config.limits.tail_work_settle_timeout = TAIL_WORK_SETTLE_TIMEOUT;
        }),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    let agent = agent_key!(CALLER_AGENT_TYPE, "return-cutoff");
    let worker = fixture
        .executor
        .start_agent(&fixture.caller.id, agent.clone())
        .await?;

    let timers = return_cutoffs_leave_their_timers_incomplete(&fixture, &agent, &worker).await?;
    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
    reconstruction_does_not_run_the_cutoff_tails(&fixture, &agent, &worker, timers).await
}

/// The tool returns while its guest tails still run: the generated Rust wrapper finishes stdout
/// before export publication, even when a spawned task retains a clone of the writer, the
/// file-writing suffix does not run, and both tails leave their timer import incomplete.
/// Returns the `Start` indexes of the two timers.
async fn return_cutoffs_leave_their_timers_incomplete(
    fixture: &RustProviderFixture,
    agent: &ParsedAgentKey,
    worker: &OwnedAgentId,
) -> anyhow::Result<Vec<OplogIndex>> {
    let executor = &fixture.executor;
    for (mode, terminal) in [
        ("late", "finished"),
        ("infinite", "finished"),
        ("unused-live", "finished"),
        ("finished", "finished"),
        (
            "failed",
            "failed:ByteStreamFailure::Failed(\"stream producer failed\")",
        ),
    ] {
        let evidence: RedactionEvidence = within(
            CALL_TIMEOUT,
            format!("the return-cutoff-{mode} stream case"),
            executor.invoke_and_await_agent(
                &fixture.caller,
                agent,
                "redaction_stream_case",
                data_value!(format!("return-cutoff-{mode}")),
            ),
        )
        .await??
        .into_typed()?;
        assert_eq!(evidence.output, b"marker:", "{mode}");
        assert_eq!(evidence.stdout_terminal, terminal, "{mode}");
        assert_eq!(evidence.outcome, "ok", "{mode}");
    }
    let evidence: StreamEvidence = executor
        .invoke_and_await_agent(
            &fixture.caller,
            agent,
            "collect_capable",
            data_value!("return-cutoff-file:/return-cutoff", vec![17_u8, 201, 0, 43]),
        )
        .await?
        .into_typed()?;
    assert_evidence(&evidence, &[17, 201, 0, 43], 1, 4);
    let contents: String = executor
        .invoke_and_await_agent(
            &fixture.caller,
            agent,
            "read_owner_file",
            data_value!("/return-cutoff"),
        )
        .await?
        .into_typed()?;
    assert_eq!(contents, "before");
    assert!(
        executor
            .get_file_contents(worker, "/return-cutoff-late")
            .await
            .is_err()
    );
    let entries = executor.get_oplog(worker, OplogIndex::INITIAL).await?;
    let timers: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start) if start.function_name.ends_with(WAIT_FOR_SUFFIX) => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        timers.len(),
        2,
        "both tails must enter a timer import before return"
    );
    for timer in &timers {
        assert_eq!(
            entries.call(*timer).terminal_count(),
            0,
            "a return cutoff must leave its ordinary timer incomplete"
        );
    }
    Ok(timers)
}

/// After the restart, the agent replays without running the file-writing suffix, without a
/// terminal for the cutoff timers, and without an `Error` entry.
async fn reconstruction_does_not_run_the_cutoff_tails(
    fixture: &RustProviderFixture,
    agent: &ParsedAgentKey,
    worker: &OwnedAgentId,
    timers: Vec<OplogIndex>,
) -> anyhow::Result<()> {
    let executor = &fixture.executor;
    let replayed = replay_probe(executor, &fixture.caller, agent).await?;
    assert_eq!(replayed, "replayed");
    let contents: String = executor
        .invoke_and_await_agent(
            &fixture.caller,
            agent,
            "read_owner_file",
            data_value!("/return-cutoff"),
        )
        .await?
        .into_typed()?;
    assert_eq!(
        contents, "before",
        "reconstruction must not run the file-writing suffix"
    );
    assert!(
        executor
            .get_file_contents(worker, "/return-cutoff-late")
            .await
            .is_err()
    );
    let replayed = executor.get_oplog(worker, OplogIndex::INITIAL).await?;
    for timer in timers {
        assert_eq!(
            replayed.call(timer).terminal_count(),
            0,
            "completed reconstruction must not repair or cancel a cutoff timer"
        );
    }
    assert_no_error_entries(&replayed, "the reconstructed history");
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn output_producer_can_await_tools_live_and_after_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::configured(|config| {
            config.oplog.default_snapshotting = SnapshotPolicy::Disabled;
        }),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());

    let targets = producers_await_tools_live(&fixture).await?;
    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
    reconstructed_producers_keep_their_tool_writes(&fixture, targets).await
}

/// A producer that awaits tools publishes every result in order. The capable producer crashes
/// after its first tool completed its filesystem write, while a promise holds back the second
/// tool, and its recovery neither duplicates nor reorders the writes. Returns each target agent
/// and whether it is the capable one.
async fn producers_await_tools_live(
    fixture: &RustProviderFixture,
) -> anyhow::Result<Vec<(ParsedAgentKey, bool)>> {
    let executor = &fixture.executor;
    let collector = agent_key!(CALLER_AGENT_TYPE, "output-tool-collector");
    let mut targets = Vec::new();
    for capable in [false, true] {
        let name = format!("output-tool-{capable}");
        let agent = agent_key!(CALLER_AGENT_TYPE, name.clone());
        let worker = executor
            .start_agent(&fixture.caller.id, agent.clone())
            .await?;
        let gate = if capable {
            Some(
                executor
                    .invoke_and_await_agent(
                        &fixture.caller,
                        &agent,
                        "native_veto_gate",
                        data_value!(),
                    )
                    .await?
                    .into_typed::<PromiseId>()?,
            )
        } else {
            None
        };
        let checkpoint = executor.oplog_max_index(&worker).await?;
        let collect = executor.invoke_and_await_agent(
            &fixture.caller,
            &collector,
            "collect_tool_results",
            data_value!(name, capable, gate.clone()),
        );
        let crash = async {
            if let Some(gate) = gate {
                // The first capable tool has completed its filesystem write; the promise
                // prevents admission of the second tool.
                let what = "the producer to publish its first tool result";
                within(
                    SETTLE_TIMEOUT,
                    what,
                    poll_until(SETTLE_TIMEOUT, PRODUCER_POLL_INTERVAL, what, || async {
                        let oplog = executor.get_oplog(&worker, checkpoint).await?;
                        let items = recorded_string_items(&oplog)?;
                        if items == ["before-tool", "first"] {
                            Ok(Ok(()))
                        } else {
                            Ok(Err(format!("items: {items:?}")))
                        }
                    }),
                )
                .await??;
                executor.simulated_crash(&worker).await?;
                executor
                    .complete_promise(&executor.context.default_environment_id, &gate, Vec::new())
                    .await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let (output, crashed) = tokio::join!(collect, crash);
        crashed?;
        let output: Vec<String> = output?.into_typed()?;
        assert_eq!(output, ["before-tool", "first", "second"]);
        if capable {
            let order: String = executor
                .invoke_and_await_agent(
                    &fixture.caller,
                    &agent,
                    "read_owner_file",
                    data_value!("/capable-order.log".to_string()),
                )
                .await?
                .into_typed()?;
            assert_eq!(
                order, "firstsecond",
                "mid-invocation recovery duplicated or reordered tool writes"
            );
        }
        targets.push((agent, capable));
    }
    Ok(targets)
}

/// After the restart, each target replays, and the capable one keeps its tool writes once and in
/// order.
async fn reconstructed_producers_keep_their_tool_writes(
    fixture: &RustProviderFixture,
    targets: Vec<(ParsedAgentKey, bool)>,
) -> anyhow::Result<()> {
    let executor = &fixture.executor;
    for (agent, capable) in targets {
        let result = replay_probe(executor, &fixture.caller, &agent).await?;
        assert_eq!(result, "replayed");
        if capable {
            let order: String = executor
                .invoke_and_await_agent(
                    &fixture.caller,
                    &agent,
                    "read_owner_file",
                    data_value!("/capable-order.log".to_string()),
                )
                .await?
                .into_typed()?;
            assert_eq!(
                order, "firstsecond",
                "reconstruction duplicated or reordered tool writes"
            );
        }
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn output_producer_trap_and_deadline_fail_the_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_api_grpc::invocation_session_protocol::InvocationSessionState;
    use golem_api_grpc::proto::golem::worker::{
        InvocationRequest, invocation_request, invocation_response, invocation_session_completion,
    };

    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.limits.max_invocation_duration = Some(Duration::from_secs(2));
                config.retry.max_attempts = 1;
                config.suspend.suspend_after = Duration::from_secs(120);
                config.suspend.wait_suspend_grace = Duration::from_secs(120);
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    for mode in ["trap", "deadline", "complete"] {
        let agent = agent_key!("ToolStreamingCaller", format!("producer-{mode}"));
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        let gate = executor
            .invoke_and_await_agent(&component, &agent, "native_veto_gate", data_value!())
            .await?
            .into_typed::<PromiseId>()?;
        let metadata = executor.get_worker_metadata(&worker).await?;
        let checkpoint = executor.oplog_max_index(&worker).await?;
        let key = IdempotencyKey::fresh();
        let request_start = executor
            .invocation(&component, "produce_terminal")
            .on_agent(&worker)
            .allow_streams()
            .idempotency_key(&key)
            .with_request_key()
            .fresh_attempt()
            .expect_fingerprint(metadata.fingerprint.0)
            .input(data_value!(mode.to_string(), gate.clone()))?
            .build()?;
        let request = InvocationRequest {
            request: Some(invocation_request::Request::Start(request_start)),
        };
        let mut state = InvocationSessionState::default();
        state
            .validate_trusted_request(&request)
            .map_err(anyhow::Error::msg)?;
        let (requests, receiver) = tokio::sync::mpsc::channel(1);
        requests.send(request).await?;
        let mut responses = executor
            .client
            .clone()
            .invoke_agent_session(ReceiverStream::new(receiver))
            .await?
            .into_inner();
        let mut items = Vec::new();
        let mut result_seen = false;
        let mut finishes = 0;
        let mut output_terminals = 0;
        while let Some(response) = responses.message().await? {
            state
                .validate_response(&response)
                .map_err(anyhow::Error::msg)?;
            match response.response {
                Some(invocation_response::Response::Accepted(_))
                | Some(invocation_response::Response::Ready(_)) => {}
                Some(invocation_response::Response::Result(_)) => result_seen = true,
                Some(invocation_response::Response::OutputItem(item)) => {
                    assert!(result_seen, "producer ran before its stream was returned");
                    assert_eq!(item.producer_sequence, items.len() as u64);
                    let Some(golem_schema::proto::golem::schema::schema_value::Value::StringValue(
                        value,
                    )) = item.value.and_then(|value| value.value)
                    else {
                        anyhow::bail!("expected string output");
                    };
                    items.push(value);
                    if items.len() == 1 {
                        assert_eq!(items[0], "before-terminal");
                        executor
                            .complete_promise(
                                &executor.context.default_environment_id,
                                &gate,
                                Vec::new(),
                            )
                            .await?;
                    }
                }
                Some(invocation_response::Response::StreamEnd(end)) => {
                    output_terminals += 1;
                    match StreamTerminal::try_from(end.outcome.expect("output terminal"))
                        .map_err(anyhow::Error::msg)?
                    {
                        StreamTerminal::Finished => assert_eq!(mode, "complete"),
                        StreamTerminal::Failed(error) => {
                            assert_ne!(mode, "complete", "successful producer failed: {error:?}");
                        }
                        StreamTerminal::ConsumerCancelled { .. } => {
                            anyhow::bail!("producer output was cancelled by its consumer");
                        }
                    }
                }
                Some(invocation_response::Response::Finished(finished)) => {
                    finishes += 1;
                    match finished.outcome {
                        Some(invocation_session_completion::Outcome::Success(_)) => {
                            assert_eq!(mode, "complete")
                        }
                        Some(invocation_session_completion::Outcome::Failure(_)) => {
                            assert_ne!(mode, "complete")
                        }
                        None => anyhow::bail!("missing invocation outcome"),
                    }
                }
                other => anyhow::bail!("unexpected producer response: {other:?}"),
            }
        }
        assert!(state.is_complete());
        assert_eq!(finishes, 1);
        assert_eq!(output_terminals, 1);
        let oplog = executor.get_oplog(&worker, checkpoint.next()).await?;
        let recorded = recorded_string_items(&oplog)?;
        if mode == "complete" {
            assert_eq!(items, ["before-terminal", "completed"]);
            assert_eq!(recorded, items);
        } else {
            assert_eq!(recorded, ["before-terminal"]);
            assert_eq!(items, recorded);
            executor
                .wait_for_status(&worker, AgentStatus::Failed, Duration::from_secs(10))
                .await?;
            let errors: Vec<_> = oplog
                .iter()
                .filter_map(|entry| match &entry.entry {
                    PublicOplogEntry::Error(error) => Some(error.error.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(errors.len(), 1, "{mode}: {errors:?}");
            if mode == "deadline" {
                assert!(
                    errors[0].contains("maximum invocation duration of 2s"),
                    "{errors:?}"
                );
            } else {
                assert!(errors[0].contains("unreachable"), "{errors:?}");
            }
            assert!(
                !oplog.iter().any(|entry| matches!(
                    entry.entry,
                    PublicOplogEntry::AgentInvocationFinished(_)
                ))
            );
        }
    }
    Ok(())
}

/// The caller starts a short tool call, blocks once on a timer and then only yields while it polls
/// the result. A yield is not a blocked wait, so the result must not reach the guest while it
/// yields, and a rebuild must replay the call with the result at the same guest boundary.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn yielding_guest_receives_tool_result_only_at_a_blocked_wait(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::configured(|config| {
            config.oplog.default_snapshotting = SnapshotPolicy::Disabled;
        }),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    let agent = agent_key!(CALLER_AGENT_TYPE, "yielding-tool-result");
    let worker_id = fixture
        .executor
        .start_agent(&fixture.caller.id, agent.clone())
        .await?;

    let observed_while_yielding: bool = fixture
        .executor
        .invoke_and_await_agent(
            &fixture.caller,
            &agent,
            "yielding_tool_result_observation",
            data_value!(100_000u32),
        )
        .await?
        .into_typed()?;
    assert!(
        !observed_while_yielding,
        "the tool result reached a guest that only yielded"
    );
    let recorded = fixture.executor.stored_oplog(&worker_id.agent_id).await;

    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
    let executor = &fixture.executor;
    let replayed = within(
        RESTART_CALL_TIMEOUT,
        "the rebuild to replay the tool result",
        replay_probe(executor, &fixture.caller, &agent),
    )
    .await??;
    assert_eq!(replayed, "replayed");
    let rebuilt = executor.stored_oplog(&worker_id.agent_id).await;
    assert_eq!(
        &rebuilt[..recorded.len()],
        &recorded[..],
        "the rebuild changed the recorded history"
    );
    Ok(())
}
