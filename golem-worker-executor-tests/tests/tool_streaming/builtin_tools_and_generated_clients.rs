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

//! Generated TypeScript, Scala and MoonBit tool clients, the native external tool session, and
//! the built-in filesystem, node, npm, npx and tsc tools.

use super::standalone_fixture::BaselineOwnerComponentService;
use super::support::{
    CALLER_AGENT_TYPE, ToolCallerFixture, bool_input, merge_deployment, optional_u32,
    report_active_on_timeout, set_filesystem_access, string_input,
};
use super::*;
use golem_common::model::AgentId;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::schema::tool::Tool;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_test_framework::oplog::OplogView;
use golem_worker_executor_test_utils::Teardown;
use test_r::{test, timeout};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[derive(Debug, FromSchema)]
struct TsStreamEvidence {
    output: Vec<u8>,
    bytes_read: u64,
}

#[derive(Debug, FromSchema)]
struct TsCompletionEvidence {
    output: Vec<u8>,
    stdout_terminal: String,
    result_terminal: String,
}

#[derive(Debug, FromSchema)]
struct TsDualOutputEvidence {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    result_terminal: String,
}

#[derive(Debug, FromSchema)]
struct ScalaStreamEvidence {
    output: String,
    bytes_read: i64,
}

#[derive(Debug, FromSchema)]
struct ScalaCleanupEvidence {
    error: String,
    stdin_cancelled: bool,
    stdout_terminal: String,
}

#[derive(Debug, FromSchema)]
struct ScalaOutputEvidence {
    bytes: Vec<i32>,
    terminal: String,
    result: String,
}

#[derive(Debug, FromSchema)]
struct ScalaDualOutputEvidence {
    stdout: Vec<i32>,
    stderr: Vec<i32>,
    result: String,
}

async fn invoke_cli_tool_version(
    fixture: &ToolCallerFixture,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    tool_name: &str,
    expected_version: &str,
    expected_stdout: &str,
) -> anyhow::Result<()> {
    let provider = fixture.store_provider(deps, provider).await?;
    let mut deployment = ToolDeployment::new(fixture.context.account_id, &provider.component)
        .tools(provider.metadata.tools)
        .filesystem_access("capable-streaming", ToolFilesystemAccess::Allowed)
        .bound_to(CALLER_AGENT_TYPE)
        .build();
    set_filesystem_access(&mut deployment, ToolFilesystemAccess::Allowed);
    fixture.deploy(deployment);

    let evidence: CliToolEvidence = fixture
        .executor
        .invoke_and_await_agent(
            &fixture.caller,
            &agent_key!("ToolStreamingCaller", format!("{tool_name}-version")),
            "builtin_cli",
            data_value!(tool_name, "/workspace", vec!["--version"]),
        )
        .await?
        .into_typed()?;
    assert_eq!(evidence.exit_code, 0);
    assert!(evidence.stderr.is_empty());
    let stdout = String::from_utf8(evidence.stdout)?;
    if expected_version.is_empty() {
        assert!(stdout.starts_with('v'));
        assert!(stdout.ends_with('\n'));
    } else {
        assert_eq!(stdout, expected_stdout);
    }
    Ok(())
}

async fn exercise_npm_lifecycle_completion(
    executor: &TestWorkerExecutor,
    caller_component: &ComponentDto,
) -> anyhow::Result<()> {
    for (name, extension, source, expected_code, expected_stdout, expected_stderr) in [
        (
            "missing-ts",
            "ts",
            "import './normalizeWhitespace.test.ts';",
            1,
            "",
            "ERR_MODULE_NOT_FOUND",
        ),
        (
            "missing-cjs",
            "cjs",
            "require('./normalizeWhitespace.test.cjs');",
            1,
            "",
            "MODULE_NOT_FOUND",
        ),
        (
            "missing-esm",
            "mjs",
            "import './normalizeWhitespace.test.mjs';",
            1,
            "",
            "ERR_MODULE_NOT_FOUND",
        ),
        (
            "throw",
            "cjs",
            "throw new Error('controlled child failure');",
            1,
            "",
            "controlled child failure",
        ),
        (
            "exit-seven",
            "cjs",
            "process.stdout.write('before exit\\n'); process.exit(7);",
            7,
            "before exit\n",
            "",
        ),
        (
            "exit-code-seven",
            "cjs",
            "process.stderr.write('diagnostic\\n'); process.exitCode = 7;",
            7,
            "",
            "diagnostic\n",
        ),
        (
            "success",
            "cjs",
            "process.stdout.write('child success\\n');",
            0,
            "child success\n",
            "",
        ),
        (
            "warning",
            "cjs",
            "process.stderr.write('successful warning\\n');",
            0,
            "",
            "successful warning\n",
        ),
    ] {
        let owner = format!("npm-lifecycle-{name}");
        let fixture = serde_json::json!({ "extension": extension, "source": source });
        let setup = format!(
            r##"
const fs = require('node:fs');
const fixture = {fixture};
fs.mkdirSync('tests', {{ recursive: true }});
fs.writeFileSync('tests/run.' + fixture.extension, fixture.source);
fs.writeFileSync('package.json', JSON.stringify({{
  name: 'npm-status-fixture', version: '1.0.0', private: true, type: 'module',
  scripts: {{
    test: 'node tests/run.' + fixture.extension,
    posttest: `node -e "require('node:fs').writeFileSync('posttest-ran', 'yes')"`
  }}
}}));
"##
        );
        let setup_result = invoke_cli_tool(
            executor,
            caller_component,
            &owner,
            "node",
            "/workspace",
            vec!["-e", &setup],
        )
        .await?;
        assert_eq!(setup_result.exit_code, 0, "{name}: {setup_result:?}");
        assert!(setup_result.stdout.is_empty());
        assert!(setup_result.stderr.is_empty());

        let result = invoke_cli_tool(
            executor,
            caller_component,
            &owner,
            "npm",
            "/workspace",
            vec!["test"],
        )
        .await?;
        let stdout = String::from_utf8(result.stdout)?;
        let stderr = String::from_utf8(result.stderr)?;
        assert_eq!(
            result.exit_code, expected_code,
            "{name}: stdout={stdout}; stderr={stderr}"
        );
        if !expected_stdout.is_empty() {
            assert!(stdout.contains(expected_stdout), "{name}: {stdout}");
        }
        if expected_stderr.is_empty() {
            assert!(stderr.is_empty(), "{name}: {stderr}");
        } else {
            assert!(stderr.contains(expected_stderr), "{name}: {stderr}");
        }

        // Check the lifecycle effect separately from the command's return value.
        let posttest = invoke_cli_tool(
            executor,
            caller_component,
            &owner,
            "node",
            "/workspace",
            vec![
                "-e",
                "console.log(require('node:fs').existsSync('posttest-ran'))",
            ],
        )
        .await?;
        assert_eq!(posttest.exit_code, 0, "{name}: {posttest:?}");
        assert_eq!(
            posttest.stdout,
            if expected_code == 0 {
                b"true\n".as_slice()
            } else {
                b"false\n".as_slice()
            },
            "{name}"
        );
        assert!(posttest.stderr.is_empty());

        // A failed child must not poison the next tool invocation on the same owner.
        let followup = invoke_cli_tool(
            executor,
            caller_component,
            &owner,
            "npm",
            "/workspace",
            vec!["--version"],
        )
        .await?;
        assert_eq!(followup.exit_code, 0, "{name}: {followup:?}");
        assert_eq!(followup.stdout, b"10.9.9\n", "{name}");
        assert!(followup.stderr.is_empty());
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn typescript_generated_client_streams_live(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_ts_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_ts_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::for_context(&context));
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            ..Default::default()
        },
    )
    .await?;

    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
        .store()
        .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let provider_path = deps
        .component_directory
        .join(format!("{}.wasm", provider.wasm_name));
    let metadata = extract_component_metadata(&provider_path, false, true).await?;
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(
            ToolDeployment::new(context.account_id, &provider_component)
                .tools(metadata.tools)
                .bound_to("TsToolStreamingCaller")
                .build(),
        ),
    );

    let agent_id = agent_key!("TsToolStreamingCaller", "ts-live");
    let worker = executor
        .start_agent(&caller_component.id, agent_id.clone())
        .await?;
    let evidence: TsStreamEvidence = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "markerBeforeEof",
            data_value!(b"typescript-live".to_vec()),
        )
        .await?
        .into_typed()?;
    assert_eq!(evidence.output, b"ts-marker:typescript-live");
    assert_eq!(evidence.bytes_read, 15);

    for await_timer in [false, true] {
        let evidence: TsStreamEvidence = executor
            .invoke_and_await_agent(
                &caller_component,
                &agent_id,
                "timerExportBoundary",
                data_value!(await_timer),
            )
            .await?
            .into_typed()?;
        assert_eq!(evidence.output, b"ts-before-return:");
        assert_eq!(evidence.bytes_read, 0);
        let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let promises = oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(start)
                    if start.function_name == "golem::api::create_promise" =>
                {
                    Some((entry.oplog_index, start.parent_start_index))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            promises.len(),
            usize::from(await_timer) + 1,
            "the JavaScript binding drains referenced timers before export publication"
        );
        let (promise, parent) = promises.last().unwrap();
        let parent = parent.expect("the timer belongs to its tool entity");
        assert!(oplog.iter().any(|entry| entry.oplog_index == parent
            && matches!(&entry.entry, PublicOplogEntry::Start(start)
                if start.function_name == "golem::entity::invoke")));
        let promise_end = oplog
            .iter()
            .find(|entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == *promise))
            .expect("the timer creates its promise successfully");
        let entity_end = oplog
            .iter()
            .find(|entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == parent))
            .expect("the tool returns successfully");
        assert!(promise_end.oplog_index < entity_end.oplog_index);
    }

    let failure: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "typedStdoutFailure",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(failure, "resource-exhausted");

    let declared: TsCompletionEvidence = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "declaredErrorCompletion",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(declared.output, b"ts-declared:");
    assert_eq!(declared.stdout_terminal, "finished");
    assert_eq!(declared.result_terminal, "declared-error");

    let dual: TsDualOutputEvidence = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "dualOutputDeclaredError",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(dual.stdout, vec![0, 127, 128, 255]);
    assert_eq!(dual.stderr, vec![255, 128, 1, 2]);
    assert_eq!(dual.result_terminal, "declared-error");

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn scala_generated_client_streams_live(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_scala")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::for_context(&context));
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            ..Default::default()
        },
    )
    .await?;

    let stored_component = executor
        .component_dep(&context.default_environment_id, component)
        .store()
        .await?;
    let component_path = deps
        .component_directory
        .join(format!("{}.wasm", component.wasm_name));
    let metadata = extract_component_metadata(&component_path, false, true).await?;
    environment_state.set_tool_deployment(
        context.default_environment_id,
        stored_component.id,
        stored_component.revision,
        Some(
            ToolDeployment::new(context.account_id, &stored_component)
                .tools(metadata.tools)
                .bound_to("ScalaToolStreamingCaller")
                .build(),
        ),
    );

    let agent_id = agent_key!("ScalaToolStreamingCaller", "scala-live");
    let evidence: ScalaStreamEvidence = executor
        .invoke_and_await_agent(
            &stored_component,
            &agent_id,
            "markerBeforeEof",
            data_value!("scala-live"),
        )
        .await?
        .into_typed()?;
    assert_eq!(evidence.output, "scala-marker:scala-live");
    assert_eq!(evidence.bytes_read, 10);

    for (mode, terminal, result) in [
        ("finish", "finished", "done"),
        ("fail", "failed:stream producer failed", "done"),
        ("unit", "finished", "unit"),
        ("plain", "none", "plain"),
    ] {
        let output: ScalaOutputEvidence = executor
            .invoke_and_await_agent(
                &stored_component,
                &agent_id,
                "outputEvidence",
                data_value!(mode),
            )
            .await?
            .into_typed()?;
        assert_eq!(
            output.bytes,
            if mode == "plain" {
                vec![]
            } else {
                vec![0, 127, 128, 255]
            },
            "{mode}"
        );
        assert_eq!(output.terminal, terminal, "{mode}");
        assert_eq!(output.result, result, "{mode}");
    }

    let cleanup: ScalaCleanupEvidence = executor
        .invoke_and_await_agent(
            &stored_component,
            &agent_id,
            "invalidCommandPathCleanup",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(cleanup.error, "invalid-command-path:missing");
    assert!(cleanup.stdin_cancelled);
    assert_eq!(cleanup.stdout_terminal, "failed");

    let declared: ScalaOutputEvidence = executor
        .invoke_and_await_agent(
            &stored_component,
            &agent_id,
            "declaredErrorCompletion",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(
        declared.bytes,
        b"scala-declared:"
            .iter()
            .map(|byte| i32::from(*byte))
            .collect::<Vec<_>>()
    );
    assert_eq!(declared.terminal, "finished");
    assert_eq!(declared.result, "declared:expected");

    let dual: ScalaDualOutputEvidence = executor
        .invoke_and_await_agent(
            &stored_component,
            &agent_id,
            "dualOutputDeclaredError",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(dual.stdout, vec![0, 127, 255]);
    assert_eq!(dual.stderr, vec![128, 1, 2]);
    assert_eq!(dual.result, "declared:dual-expected");

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn moonbit_generated_client_streams_live(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_moonbit")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::for_context(&context));
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            ..Default::default()
        },
    )
    .await?;

    let stored_component = executor
        .component_dep(&context.default_environment_id, component)
        .store()
        .await?;
    let component_path = deps
        .component_directory
        .join(format!("{}.wasm", component.wasm_name));
    let metadata = extract_component_metadata(&component_path, false, true).await?;
    environment_state.set_tool_deployment(
        context.default_environment_id,
        stored_component.id,
        stored_component.revision,
        Some(
            ToolDeployment::new(context.account_id, &stored_component)
                .tools(metadata.tools)
                .bound_to("MoonBitToolStreamingCaller")
                .build(),
        ),
    );

    let agent_id = agent_key!("MoonBitToolStreamingCaller", "moonbit-live");
    let worker_id = executor
        .start_agent(&stored_component.id, agent_id.clone())
        .await?;
    let owned_agent_id = worker_id.clone();
    let payload = b"moonbit-live".to_vec();
    let payload_value = TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::binary(BinaryRestrictions::default())),
        SchemaValue::Binary(BinaryValuePayload {
            bytes: payload.clone(),
            mime_type: None,
        }),
    );
    let bytes_read: u64 = report_active_on_timeout(
        &executor,
        &owned_agent_id,
        "MoonBit streaming call",
        executor.invoke_and_await_agent(
            &stored_component,
            &agent_id,
            "marker_before_eof",
            build_input_record(vec![payload_value])?,
        ),
    )
    .await?
    .into_typed()?;
    assert_eq!(bytes_read, payload.len() as u64);

    let explicit_failure: String = executor
        .invoke_and_await_agent(
            &stored_component,
            &agent_id,
            "explicit_stdout_failure",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(explicit_failure, "resource-exhausted:ok");

    let declared: String = executor
        .invoke_and_await_agent(
            &stored_component,
            &agent_id,
            "declared_error_completion",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(declared, "finished:declared:expected");

    let dual: MoonBitDualOutputEvidence = executor
        .invoke_and_await_agent(
            &stored_component,
            &agent_id,
            "dual_output_declared_error",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(dual.stdout, b"moon-out:\x00\xff");
    assert_eq!(dual.stderr, b"moon-err:\x80!");
    assert_eq!(dual.result, "declared:dual-expected");

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn native_external_tool_session_delivers_stdout_before_input_eof(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    standalone_session_reconstruction(
        last_unique_id,
        deps,
        provider,
        caller,
        false,
        StandaloneRecovery::Executor,
    )
    .await
}

#[test]
#[timeout("3m")]
async fn host_primary_session_recovers_across_executor_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    standalone_session_reconstruction(
        last_unique_id,
        deps,
        provider,
        caller,
        true,
        StandaloneRecovery::Executor,
    )
    .await
}

#[test]
#[timeout("3m")]
async fn host_primary_session_recovers_across_repeated_crashes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    standalone_session_reconstruction(
        last_unique_id,
        deps,
        provider,
        caller,
        true,
        StandaloneRecovery::Repeated,
    )
    .await
}

#[test]
#[timeout("3m")]
async fn host_primary_session_recovers_across_late_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    standalone_session_reconstruction(
        last_unique_id,
        deps,
        provider,
        caller,
        true,
        StandaloneRecovery::Late,
    )
    .await
}

enum StandaloneRecovery {
    Executor,
    Repeated,
    Late,
}

/// Holds the first filesystem cleanup of `owner`'s primary until the test sends on the returned
/// release sender.
pub struct NativePrimaryDisposalGate {
    owner: OwnedAgentId,
    entered: tokio::sync::Semaphore,
    release: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

impl NativePrimaryDisposalGate {
    pub fn new(owner: OwnedAgentId) -> (Arc<Self>, tokio::sync::oneshot::Sender<()>) {
        let (release, receiver) = tokio::sync::oneshot::channel();
        let gate = Arc::new(Self {
            owner,
            entered: tokio::sync::Semaphore::new(0),
            release: std::sync::Mutex::new(Some(receiver)),
        });
        (gate, release)
    }

    /// Waits until the primary's disposal reached the gate.
    pub async fn entered(&self) {
        self.entered
            .acquire()
            .await
            .expect("the disposal gate semaphore is never closed")
            .forget();
    }
}

#[async_trait::async_trait]
impl golem_worker_executor::worker::WorkerDeletionHook for NativePrimaryDisposalGate {
    async fn before_filesystem_cleanup(&self, owner: &OwnedAgentId) {
        if owner == &self.owner {
            let release = self.release.lock().unwrap().take();
            if let Some(release) = release {
                self.entered.add_permits(1);
                let _ = release.await;
            }
        }
    }

    async fn before_stage(
        &self,
        _: &OwnedAgentId,
        _: golem_worker_executor::worker::WorkerDeletionStage,
    ) -> Result<(), WorkerExecutorError> {
        Ok(())
    }
}

async fn standalone_session_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    host_primary: bool,
    recovery: StandaloneRecovery,
) -> anyhow::Result<()> {
    let late_restart = matches!(recovery, StandaloneRecovery::Late);
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::for_context(&context));
    let owner_loads = Arc::new(AtomicUsize::new(0));
    let observed_loads = owner_loads.clone();
    let mut streaming = native_streaming_tool_metadata();
    streaming.commands.nodes[0].name = "native-streaming".to_string();
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        native_tool_metadata: host_primary.then(|| streaming.clone()),
        configure: Some(Arc::new(move |config| {
            if late_restart {
                config.limits.max_invocation_duration = Some(Duration::from_secs(5));
                config.retry.max_attempts = 1;
            }
        })),
        wrap_component_service: Some(Arc::new(move |inner| {
            Arc::new(BaselineOwnerComponentService {
                inner,
                owner_loads: observed_loads.clone(),
                http_port: 0,
                extra_env: Default::default(),
                plugins: Default::default(),
            })
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let BaselineToolDeployment {
        component: caller_component,
        mut deployment,
        ..
    } = BaselineToolDeployment::store(&executor, deps, &context, provider, caller).await?;
    if host_primary {
        deployment = native_deployment_state(
            context.account_id,
            "ToolStreamingCaller",
            streaming,
            native_test_tool_metadata(),
        );
        standalone_fixture::configure_standalone_declarations(&mut deployment);
    }
    let tool_name = if host_primary {
        "native-streaming"
    } else {
        "streaming"
    };
    let tool = ToolName::try_from(tool_name).unwrap();
    deployment
        .registered_tools
        .get_mut(&tool)
        .unwrap()
        .registration
        .configuration
        .binding
        .filesystem_access = ToolFilesystemAccess::Allowed;
    let tool_type_id = deployment.registered_tools[&tool].type_id;
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    let key = IdempotencyKey::fresh();
    let mut call = executor
        .standalone_tool(
            &caller_component,
            tool_type_id,
            tool_name,
            "run",
            &key,
            ToolModeInput {
                mode: if host_primary { "echo" } else { "marker-echo" }.into(),
            }
            .into_typed_schema_value()?,
        )
        .await?;
    let worker_id = call.owned.clone();
    let tool_request = call.request.external_tool.as_mut().unwrap();
    tool_request.stdin = true;
    tool_request.stdout = true;
    let (sender, receiver) = tokio::sync::mpsc::channel(8);
    let start_request = InvocationRequest {
        request: Some(invocation_request::Request::Start(call.request)),
    };
    sender.send(start_request.clone()).await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let acceptance = responses
        .message()
        .await?
        .expect("native session acceptance");
    let Some(invocation_response::Response::Accepted(accepted)) = acceptance.response else {
        anyhow::bail!("native session was not accepted: {acceptance:?}");
    };
    let stdin_id = accepted
        .stream_mappings
        .iter()
        .find(|mapping| mapping.tool_byte_stream_role == Some(ToolByteStreamRole::Stdin as i32))
        .expect("stdin role")
        .transport_stream_id;
    let stdout_id = accepted
        .stream_mappings
        .iter()
        .find(|mapping| mapping.tool_byte_stream_role == Some(ToolByteStreamRole::Stdout as i32))
        .expect("stdout role")
        .transport_stream_id;
    assert_ne!(stdin_id, stdout_id);
    let stdin_mapping = accepted
        .stream_mappings
        .iter()
        .find(|mapping| mapping.transport_stream_id == stdin_id)
        .expect("stdin mapping");
    let stdin_stream_id = stdin_mapping.handle.as_ref().unwrap().stream_id;
    let mut output = Vec::new();
    let mut stdout_cursor = None;
    let prefix = if host_primary { b"native:" } else { b"marker:" };
    within(
        SETTLE_TIMEOUT,
        "the stdout marker to reach the native session before input EOF",
        async {
            while output.len() < prefix.len() {
                match responses
                    .message()
                    .await?
                    .expect("stdout before EOF")
                    .response
                {
                    Some(invocation_response::Response::OutputItem(item)) => {
                        assert_eq!(item.transport_stream_id, stdout_id);
                        stdout_cursor = Some(StreamCursor {
                            stream_id: item.durable_stream_id,
                            last_observed_offset: Some(item.durable_offset),
                        });
                        output.extend(item.packed_u8);
                    }
                    other => {
                        anyhow::bail!("expected stdout before submitting stdin, got {other:?}")
                    }
                }
            }
            Ok::<_, anyhow::Error>(())
        },
    )
    .await??;
    assert_eq!(output, prefix);
    if host_primary {
        assert_eq!(owner_loads.load(Ordering::SeqCst), 0);
        assert_eq!(executor.native_test_effect_count(), 1);
    }
    let mut changed = start_request.clone();
    let Some(invocation_request::Request::Start(start)) = &mut changed.request else {
        unreachable!()
    };
    start.external_tool.as_mut().unwrap().stdout = false;
    let mut retry = executor
        .client
        .clone()
        .invoke_agent_session(tokio_stream::iter([changed]))
        .await?
        .into_inner();
    let rejected = retry
        .message()
        .await?
        .expect("changed declaration response");
    assert!(
        matches!(rejected.response, Some(invocation_response::Response::Rejected(ref error)) if error.reason == InvocationRejectionReason::IdempotencyConflict as i32),
        "{rejected:?}"
    );

    // Reattach by the committed offset after losing the generation, without repeating its prefix.
    let executor = if !matches!(recovery, StandaloneRecovery::Executor) {
        let (gate, release) = NativePrimaryDisposalGate::new(call.owned.clone());
        executor.set_worker_deletion_hook(gate.clone());
        let first = if late_restart {
            None
        } else {
            Some(
                executor
                    .signal_simulated_crash(&call.owned.agent_id)
                    .await?,
            )
        };
        // A deadline selects failure without a Restart; the late Restart must replace it.
        within(
            SETTLE_TIMEOUT,
            "the native primary to enter disposal",
            gate.entered(),
        )
        .await?;
        let late = executor
            .signal_simulated_crash(&call.owned.agent_id)
            .await?;
        let _ = release.send(());
        if let Some(first) = first {
            within(SETTLE_TIMEOUT, "the first native restart to finish", first).await??;
        }
        within(SETTLE_TIMEOUT, "the late native restart to finish", late).await??;
        executor
    } else {
        executor.restart(Teardown::Drop).await?
    };
    let Some(invocation_request::Request::Start(start)) = start_request.request else {
        unreachable!()
    };
    let (resumed_sender, receiver) = tokio::sync::mpsc::channel(8);
    resumed_sender
        .send(InvocationRequest {
            request: Some(invocation_request::Request::ResumeAttach(ResumeAttach {
                idempotency_key: accepted.idempotency_key,
                agent_id: accepted.agent_id,
                environment_id: start.environment_id,
                attachment_id: accepted.attachment_id,
                attempt_id: Some(uuid::Uuid::new_v4().into()),
                expected_callee_fingerprint: accepted.callee_fingerprint,
                expected_epoch: accepted.epoch,
                operation: ResumeOperation::Takeover as i32,
                cursors: vec![stdout_cursor.unwrap()],
                auth_ctx: start.auth_ctx,
                caller: start.caller,
            })),
        })
        .await?;
    let mut resumed = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let response = resumed.message().await?.expect("takeover acceptance");
    let Some(invocation_response::Response::Accepted(resumed_accepted)) = response.response else {
        anyhow::bail!("takeover failed: {response:?}");
    };
    assert_eq!(resumed_accepted.epoch, accepted.epoch + 1);
    assert_eq!(
        resumed_accepted.stream_mappings.len(),
        accepted.stream_mappings.len()
    );
    for original in &accepted.stream_mappings {
        let resumed = resumed_accepted
            .stream_mappings
            .iter()
            .find(|mapping| mapping.transport_stream_id == original.transport_stream_id)
            .unwrap();
        assert_eq!(resumed.handle, original.handle);
        assert_eq!(resumed.role, original.role);
        assert_eq!(
            resumed.tool_byte_stream_role,
            original.tool_byte_stream_role
        );
    }
    drop(responses);
    drop(sender);
    let sender = resumed_sender;
    responses = resumed;
    let accepted = resumed_accepted;
    let bytes = vec![0, 255, 17, 128, 9];
    sender
        .send(InvocationRequest {
            request: Some(invocation_request::Request::InputItem(InputStreamItem {
                transport_stream_id: stdin_id,
                sequence: 0,
                payload: Some(input_stream_item::Payload::PackedU8(bytes.clone())),
                durable_stream_id: stdin_stream_id,
                epoch: accepted.epoch,
            })),
        })
        .await?;
    sender
        .send(InvocationRequest {
            request: Some(invocation_request::Request::StreamEnd(StreamEnd {
                transport_stream_id: stdin_id,
                producer_sequence: bytes.len() as u64,
                direction: StreamDirection::Input as i32,
                authored_by: StreamTerminalAuthor::Guest as i32,
                outcome: Some(
                    StreamTerminal::Finished
                        .try_into()
                        .map_err(anyhow::Error::msg)?,
                ),
                durable_stream_id: stdin_stream_id,
                epoch: accepted.epoch,
                ..Default::default()
            })),
        })
        .await?;
    let mut result_seen = false;
    let mut ended = false;
    let mut finished = false;
    while let Some(response) = responses.message().await? {
        match response.response {
            Some(invocation_response::Response::OutputItem(item)) => {
                assert_eq!(item.transport_stream_id, stdout_id);
                output.extend(item.packed_u8);
            }
            Some(invocation_response::Response::StreamEnd(end)) => {
                assert_eq!(
                    StreamTerminal::try_from(end.outcome.clone().expect("terminal outcome"))
                        .map_err(anyhow::Error::msg)?,
                    StreamTerminal::Finished
                );
                assert_eq!(end.transport_stream_id, stdout_id);
                assert!(!ended);
                ended = true;
            }
            Some(invocation_response::Response::Result(result)) => {
                let Some(invocation_session_result::Result::ToolResult(result)) = result.result
                else {
                    anyhow::bail!("native session returned a non-tool result");
                };
                let result: PublicExternalToolResult =
                    result.try_into().map_err(anyhow::Error::msg)?;
                let PublicExternalToolResult::Success(result) = result else {
                    anyhow::bail!("tool failed: {result:?}");
                };
                if host_primary {
                    assert!(result.result.is_none());
                } else {
                    let value = result.result.expect("stream summary");
                    let SchemaValue::Record { fields } = value.value() else {
                        panic!("summary must be a record")
                    };
                    assert_eq!(fields[1], SchemaValue::U64(bytes.len() as u64));
                    assert_eq!(fields[2], SchemaValue::Bool(false));
                }
                result_seen = true;
            }
            Some(invocation_response::Response::InputAck(_)) => {}
            Some(invocation_response::Response::Finished(completion)) => {
                assert!(
                    matches!(
                        &completion.outcome,
                        Some(invocation_session_completion::Outcome::Success(_))
                    ),
                    "native external-tool session failed: {completion:?}"
                );
                finished = true;
            }
            other => anyhow::bail!("unexpected native session response: {other:?}"),
        }
    }
    assert_eq!(output, [prefix.as_slice(), bytes.as_slice()].concat());
    assert!(result_seen && ended && finished);
    if host_primary {
        assert_eq!(owner_loads.load(Ordering::SeqCst), 0);
        // The restarted executor counts from zero.
        assert_eq!(
            executor.native_test_effect_count(),
            if matches!(recovery, StandaloneRecovery::Executor) {
                0
            } else {
                1
            },
            "the reconstructed native body replays its recorded stream prefix and does not repeat the effect before it"
        );
    }
    drop(sender);
    drop(responses);
    drop(executor);

    // Replay must reconstruct the capable body from journals with no client socket.
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        None,
    );
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let (completed_sender, completed_receiver) = tokio::sync::mpsc::channel(1);
    completed_sender
        .send(InvocationRequest {
            request: Some(invocation_request::Request::ResumeAttach(ResumeAttach {
                idempotency_key: accepted.idempotency_key,
                agent_id: accepted.agent_id,
                environment_id: accepted.environment_id,
                attachment_id: accepted.attachment_id,
                attempt_id: Some(uuid::Uuid::new_v4().into()),
                expected_callee_fingerprint: accepted.callee_fingerprint,
                expected_epoch: accepted.epoch,
                operation: ResumeOperation::Resume as i32,
                cursors: Vec::new(),
                auth_ctx: Some(executor.auth_ctx().into()),
                caller: Some(callers::account(context.account_id).into()),
            })),
        })
        .await?;
    let mut completed = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(completed_receiver))
        .await?
        .into_inner();
    let response = completed
        .message()
        .await?
        .expect("completed session acceptance");
    let Some(invocation_response::Response::Accepted(reopened)) = response.response else {
        anyhow::bail!("completed session resume failed: {response:?}");
    };
    assert_eq!(reopened.stream_mappings.len(), 2);
    for original in &accepted.stream_mappings {
        let mapping = reopened
            .stream_mappings
            .iter()
            .find(|mapping| mapping.transport_stream_id == original.transport_stream_id)
            .expect("same binding after result publication and restart");
        assert_eq!(mapping.handle, original.handle);
        assert_eq!(mapping.role, original.role);
    }
    let mut completed_result = false;
    let mut completed_finished = false;
    while let Some(response) = completed.message().await? {
        match response.response {
            Some(invocation_response::Response::Result(result)) => {
                assert!(matches!(
                    result.result,
                    Some(invocation_session_result::Result::ToolResult(_))
                ));
                completed_result = true;
            }
            Some(invocation_response::Response::Finished(completion)) => {
                assert!(matches!(
                    completion.outcome,
                    Some(invocation_session_completion::Outcome::Success(_))
                ));
                completed_finished = true;
            }
            Some(invocation_response::Response::OutputItem(_)) => {}
            Some(invocation_response::Response::StreamEnd(end)) => {
                assert_eq!(
                    StreamTerminal::try_from(end.outcome.expect("terminal outcome"))
                        .map_err(anyhow::Error::msg)?,
                    StreamTerminal::Finished
                );
            }
            other => anyhow::bail!("unexpected completed session response: {other:?}"),
        }
    }
    assert!(completed_result && completed_finished);
    drop(completed_sender);
    assert_eq!(
        executor.get_worker_metadata(&worker_id).await?.owner_kind,
        OwnerKind::StandaloneTool
    );
    let oplog = executor
        .wait_for_oplog(
            &worker_id,
            SETTLE_TIMEOUT,
            "the standalone root invocation to finish durably",
            |oplog| {
                oplog
                    .count_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_)))
                    > 0
            },
        )
        .await?;
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationStarted(_))),
        1
    );
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_))),
        1
    );
    if host_primary {
        assert_eq!(owner_loads.load(Ordering::SeqCst), 0);
        assert_eq!(executor.native_test_effect_count(), 0);
        let history = executor.stored_oplog(&worker_id.agent_id).await;
        assert!(
            !history
                .iter()
                .any(|entry| matches!(entry, OplogEntry::Snapshot { .. }))
        );
    }
    Ok(())
}

async fn exercise_filesystem_tools(
    fixture: &ToolCallerFixture,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let provider = fixture.store_provider(deps, provider).await?;
    let definitions = provider
        .metadata
        .tools
        .iter()
        .map(|definition| {
            assert!(definition.requires_filesystem);
            let name = definition
                .name()
                .expect("filesystem tool has a root command");
            (ToolName::try_from(name).unwrap(), definition.clone())
        })
        .collect::<BTreeMap<_, _>>();
    let mut deployment = provider.deployment(fixture.context.account_id, CALLER_AGENT_TYPE);
    set_filesystem_access(&mut deployment, ToolFilesystemAccess::Allowed);
    let mut denied_deployment = deployment.clone();
    set_filesystem_access(&mut denied_deployment, ToolFilesystemAccess::Denied);
    fixture.deploy(deployment);

    let agent_id = agent_key!("ToolStreamingCaller", "filesystem-tools");
    let worker_id = fixture
        .executor
        .start_agent(&fixture.caller.id, agent_id.clone())
        .await?;
    let fingerprint = fixture
        .executor
        .get_worker_metadata(&worker_id)
        .await?
        .fingerprint;
    let caller = callers::account(fixture.context.account_id);
    let path = "workspace/filesystem-tools/notes.txt".to_string();
    let owner = FilesystemToolOwner {
        fixture,
        agent_id,
        worker_id,
        fingerprint,
        caller,
        definitions,
        path,
    };

    check_write_read_edit(&owner).await?;
    check_discovery(&owner).await?;
    check_bounded_reads(&owner).await?;
    check_edit_conflicts(&owner).await?;
    check_traversal(&owner).await?;
    check_denied_access(&owner, denied_deployment).await?;
    Ok(())
}

/// The agent that [`exercise_filesystem_tools`] calls the filesystem tools as, and the notes
/// file that its phases share.
struct FilesystemToolOwner<'a> {
    fixture: &'a ToolCallerFixture,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
    fingerprint: AgentFingerprint,
    caller: Caller,
    definitions: BTreeMap<ToolName, Tool>,
    path: String,
}

/// Writes, reads and edits the notes file.
async fn check_write_read_edit(owner: &FilesystemToolOwner<'_>) -> anyhow::Result<()> {
    let FilesystemToolOwner {
        fixture,
        worker_id,
        caller,
        definitions,
        path,
        ..
    } = owner;
    let executor = &fixture.executor;
    let fingerprint = owner.fingerprint;
    let write = invoke_filesystem_tool_success(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        definitions,
        "write-file",
        filesystem_tool_input(vec![
            string_input("path", path),
            string_input("content", "one\r\ntwo\nthree"),
            bool_input("create-parent-directories", true),
        ]),
    )
    .await?;
    assert_eq!(
        write,
        SchemaValue::Record {
            fields: vec![SchemaValue::Enum { case: 0 }, SchemaValue::U64(14)]
        }
    );

    let read = invoke_filesystem_tool_success(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        definitions,
        "read-file",
        filesystem_tool_input(vec![
            string_input("path", path),
            {
                let (schema, value) = filesystem_optional_line(Some(2));
                ("start-line", schema, value)
            },
            {
                let (schema, value) = filesystem_optional_line(None);
                ("end-line", schema, value)
            },
            {
                let (schema, value) = filesystem_cursor_none();
                ("cursor", schema, value)
            },
        ]),
    )
    .await?;
    assert_eq!(
        read,
        SchemaValue::Record {
            fields: vec![
                SchemaValue::String("two\nthree".to_string()),
                SchemaValue::Option {
                    inner: Some(Box::new(SchemaValue::U64(2))),
                },
                SchemaValue::Option {
                    inner: Some(Box::new(SchemaValue::U64(3))),
                },
                SchemaValue::Option { inner: None },
            ]
        }
    );

    let edit = invoke_filesystem_tool_success(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        definitions,
        "edit-file",
        filesystem_tool_input(vec![
            string_input("path", path),
            string_input("old-text", "two\n"),
            string_input("new-text", "TWO\r\n"),
        ]),
    )
    .await?;
    assert_eq!(
        edit,
        SchemaValue::Record {
            fields: vec![
                SchemaValue::U64(1),
                SchemaValue::U64(14),
                SchemaValue::U64(15)
            ]
        }
    );

    let full_read = invoke_filesystem_tool_success(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        definitions,
        "read-file",
        filesystem_tool_input(vec![
            string_input("path", path),
            {
                let (schema, value) = filesystem_optional_line(None);
                ("start-line", schema, value)
            },
            {
                let (schema, value) = filesystem_optional_line(None);
                ("end-line", schema, value)
            },
            {
                let (schema, value) = filesystem_cursor_none();
                ("cursor", schema, value)
            },
        ]),
    )
    .await?;
    assert_eq!(
        full_read,
        SchemaValue::Record {
            fields: vec![
                SchemaValue::String("one\r\nTWO\r\nthree".to_string()),
                SchemaValue::Option {
                    inner: Some(Box::new(SchemaValue::U64(1))),
                },
                SchemaValue::Option {
                    inner: Some(Box::new(SchemaValue::U64(3))),
                },
                SchemaValue::Option { inner: None },
            ]
        }
    );
    Ok(())
}

/// Lists and searches the directory of the notes file.
async fn check_discovery(owner: &FilesystemToolOwner<'_>) -> anyhow::Result<()> {
    let FilesystemToolOwner {
        fixture,
        worker_id,
        caller,
        definitions,
        path,
        ..
    } = owner;
    let executor = &fixture.executor;
    let fingerprint = owner.fingerprint;
    let root = "workspace/filesystem-tools".to_string();
    let ls = invoke_filesystem_tool_success(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        definitions,
        "ls",
        filesystem_tool_input(vec![
            string_input("path", &root),
            (
                "max-depth",
                SchemaType::option(SchemaType::u32()),
                SchemaValue::Option { inner: None },
            ),
            (
                "glob",
                SchemaType::option(SchemaType::string()),
                SchemaValue::Option {
                    inner: Some(Box::new(SchemaValue::String("*.txt".to_string()))),
                },
            ),
            (
                "limit",
                SchemaType::option(SchemaType::u32()),
                SchemaValue::Option { inner: None },
            ),
            (
                "cursor",
                SchemaType::option(SchemaType::string()),
                SchemaValue::Option { inner: None },
            ),
        ]),
    )
    .await?;
    assert_eq!(
        ls,
        SchemaValue::Record {
            fields: vec![
                SchemaValue::List {
                    elements: vec![SchemaValue::Record {
                        fields: vec![
                            SchemaValue::String(path.clone()),
                            SchemaValue::Variant(VariantValuePayload {
                                case: 0,
                                payload: Some(Box::new(SchemaValue::U64(15))),
                            }),
                        ],
                    }],
                },
                SchemaValue::List {
                    elements: Vec::new(),
                },
                SchemaValue::Option { inner: None },
            ],
        }
    );

    let grep = invoke_filesystem_tool_success(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        definitions,
        "grep",
        filesystem_tool_input(vec![
            string_input("path", &root),
            string_input("pattern", "T.O"),
            (
                "mode",
                SchemaType::option(SchemaType::string()),
                SchemaValue::Option {
                    inner: Some(Box::new(SchemaValue::Enum { case: 1 })),
                },
            ),
            (
                "max-depth",
                SchemaType::option(SchemaType::u32()),
                SchemaValue::Option { inner: None },
            ),
            (
                "limit",
                SchemaType::option(SchemaType::u32()),
                SchemaValue::Option { inner: None },
            ),
            (
                "cursor",
                SchemaType::option(SchemaType::string()),
                SchemaValue::Option { inner: None },
            ),
            (
                "include-globs",
                SchemaType::list(SchemaType::string()),
                SchemaValue::List {
                    elements: vec![SchemaValue::String("*.txt".to_string())],
                },
            ),
            (
                "exclude-globs",
                SchemaType::list(SchemaType::string()),
                SchemaValue::List {
                    elements: Vec::new(),
                },
            ),
            bool_input("case-insensitive", false),
        ]),
    )
    .await?;
    assert_eq!(
        grep,
        SchemaValue::Record {
            fields: vec![
                SchemaValue::List {
                    elements: vec![SchemaValue::Record {
                        fields: vec![
                            SchemaValue::String(path.clone()),
                            SchemaValue::U64(2),
                            SchemaValue::String("TWO".to_string()),
                            SchemaValue::Bool(false),
                        ],
                    }],
                },
                SchemaValue::List {
                    elements: Vec::new(),
                },
                SchemaValue::Option { inner: None },
            ],
        }
    );
    Ok(())
}

/// Checks the bounded WASI stream, the oversized directory and the bounded read and grep pages.
async fn check_bounded_reads(owner: &FilesystemToolOwner<'_>) -> anyhow::Result<()> {
    let FilesystemToolOwner {
        fixture,
        agent_id,
        worker_id,
        caller,
        definitions,
        ..
    } = owner;
    let executor = &fixture.executor;
    let caller_component = &fixture.caller;
    let fingerprint = owner.fingerprint;
    let bounded_stream_probe: Vec<u64> = executor
        .invoke_and_await_agent(
            caller_component,
            agent_id,
            "probe_bounded_wasi_stream",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(bounded_stream_probe, vec![4, 0, 4]);

    executor
        .invoke_and_await_agent(
            caller_component,
            agent_id,
            "prepare_filesystem_limit_fixtures",
            data_value!(),
        )
        .await?;
    let oversized_directory = invoke_filesystem_tool_success(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        definitions,
        "ls",
        filesystem_tool_input(vec![
            string_input("path", "workspace/filesystem-tools/oversized-directory"),
            (
                "max-depth",
                SchemaType::option(SchemaType::u32()),
                SchemaValue::Option { inner: None },
            ),
            (
                "glob",
                SchemaType::option(SchemaType::string()),
                SchemaValue::Option { inner: None },
            ),
            (
                "limit",
                SchemaType::option(SchemaType::u32()),
                SchemaValue::Option { inner: None },
            ),
            (
                "cursor",
                SchemaType::option(SchemaType::string()),
                SchemaValue::Option { inner: None },
            ),
        ]),
    )
    .await?;
    let SchemaValue::Record { fields } = oversized_directory else {
        anyhow::bail!("oversized-directory ls returned a non-record result");
    };
    let [
        SchemaValue::List { elements: entries },
        SchemaValue::List {
            elements: diagnostics,
        },
        _,
    ] = fields.as_slice()
    else {
        anyhow::bail!("oversized-directory ls returned an unexpected result shape");
    };
    assert!(entries.is_empty());
    assert!(matches!(
        diagnostics.as_slice(),
        [SchemaValue::Record { fields }]
            if matches!(fields.get(1), Some(SchemaValue::Enum { case: 4 }))
    ));

    let bounded_read = invoke_filesystem_tool_success(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        definitions,
        "grep",
        filesystem_tool_input(vec![
            string_input("path", "workspace/filesystem-tools/bounded-read.txt"),
            string_input("pattern", "not-present"),
            (
                "mode",
                SchemaType::option(SchemaType::string()),
                SchemaValue::Option { inner: None },
            ),
            (
                "max-depth",
                SchemaType::option(SchemaType::u32()),
                SchemaValue::Option { inner: None },
            ),
            (
                "limit",
                SchemaType::option(SchemaType::u32()),
                SchemaValue::Option { inner: None },
            ),
            (
                "cursor",
                SchemaType::option(SchemaType::string()),
                SchemaValue::Option { inner: None },
            ),
            (
                "include-globs",
                SchemaType::list(SchemaType::string()),
                SchemaValue::List {
                    elements: Vec::new(),
                },
            ),
            (
                "exclude-globs",
                SchemaType::list(SchemaType::string()),
                SchemaValue::List {
                    elements: Vec::new(),
                },
            ),
            bool_input("case-insensitive", false),
        ]),
    )
    .await?;
    assert!(matches!(
        bounded_read,
        SchemaValue::Record { fields }
            if matches!(fields.as_slice(), [
                SchemaValue::List { elements: matches },
                SchemaValue::List { elements: diagnostics },
                SchemaValue::Option { inner: Some(_) },
            ] if matches.is_empty() && diagnostics.is_empty())
    ));
    let bounded_grep_pages: Vec<u64> = executor
        .invoke_and_await_agent(
            caller_component,
            agent_id,
            "filesystem_limit_roundtrip",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(bounded_grep_pages, vec![262_144, 4_097, 4, 0]);
    Ok(())
}

/// Rejects a stale edit and ambiguous edits, and replaces a unique text.
async fn check_edit_conflicts(owner: &FilesystemToolOwner<'_>) -> anyhow::Result<()> {
    let FilesystemToolOwner {
        fixture,
        worker_id,
        caller,
        definitions,
        path,
        ..
    } = owner;
    let executor = &fixture.executor;
    let fingerprint = owner.fingerprint;
    let stale = invoke_filesystem_tool(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        definitions,
        "edit-file",
        filesystem_tool_input(vec![
            string_input("path", path),
            string_input("old-text", "outdated"),
            string_input("new-text", "replacement"),
        ]),
    )
    .await?;
    assert_tool_error(stale, "stale-edit", "filesystem tool")?;

    let replace = invoke_filesystem_tool_success(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        definitions,
        "write-file",
        filesystem_tool_input(vec![
            string_input("path", path),
            string_input("content", "same same"),
            bool_input("create-parent-directories", false),
        ]),
    )
    .await?;
    assert_eq!(
        replace,
        SchemaValue::Record {
            fields: vec![SchemaValue::Enum { case: 1 }, SchemaValue::U64(9)]
        }
    );

    let ambiguous = invoke_filesystem_tool(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        definitions,
        "edit-file",
        filesystem_tool_input(vec![
            string_input("path", path),
            string_input("old-text", "same"),
            string_input("new-text", "different"),
        ]),
    )
    .await?;
    assert_tool_error(ambiguous, "ambiguous-edit", "filesystem tool")?;

    // "aa" occurs twice in "aaa" (at offsets 0 and 1), so the documented
    // unambiguous-edit contract requires rejecting this edit.
    let overlap_path = "workspace/filesystem-tools/overlap.txt".to_string();
    invoke_filesystem_tool_success(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        definitions,
        "write-file",
        filesystem_tool_input(vec![
            string_input("path", &overlap_path),
            string_input("content", "aaa"),
            bool_input("create-parent-directories", true),
        ]),
    )
    .await?;
    let overlapping = invoke_filesystem_tool(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        definitions,
        "edit-file",
        filesystem_tool_input(vec![
            string_input("path", &overlap_path),
            string_input("old-text", "aa"),
            string_input("new-text", "x"),
        ]),
    )
    .await?;
    assert_tool_error(overlapping, "ambiguous-edit", "filesystem tool")?;
    Ok(())
}

/// Rejects a path that leaves the workspace.
async fn check_traversal(owner: &FilesystemToolOwner<'_>) -> anyhow::Result<()> {
    let FilesystemToolOwner {
        fixture,
        worker_id,
        caller,
        definitions,
        ..
    } = owner;
    let executor = &fixture.executor;
    let fingerprint = owner.fingerprint;
    let traversal = invoke_filesystem_tool(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        definitions,
        "read-file",
        filesystem_tool_input(vec![
            string_input("path", "../outside.txt"),
            {
                let (schema, value) = filesystem_optional_line(None);
                ("start-line", schema, value)
            },
            {
                let (schema, value) = filesystem_optional_line(None);
                ("end-line", schema, value)
            },
            {
                let (schema, value) = filesystem_cursor_none();
                ("cursor", schema, value)
            },
        ]),
    )
    .await?;
    assert_tool_error(traversal, "unsafe-path", "filesystem tool")?;
    Ok(())
}

/// Replaces the deployment with `denied_deployment` and checks that a new agent cannot activate
/// `ls` or `grep`.
async fn check_denied_access(
    owner: &FilesystemToolOwner<'_>,
    denied_deployment: ToolDeploymentState,
) -> anyhow::Result<()> {
    let FilesystemToolOwner {
        fixture,
        caller,
        definitions,
        ..
    } = owner;
    let executor = &fixture.executor;
    let caller_component = &fixture.caller;
    fixture.deploy(denied_deployment);
    let denied_worker = executor
        .start_agent(
            &caller_component.id,
            agent_key!("ToolStreamingCaller", "filesystem-tools-denied"),
        )
        .await?;
    let denied_fingerprint = executor
        .get_worker_metadata(&denied_worker)
        .await?
        .fingerprint;
    for tool_name in ["ls", "grep"] {
        let input = if tool_name == "ls" {
            filesystem_tool_input(vec![
                string_input("path", "workspace"),
                (
                    "max-depth",
                    SchemaType::option(SchemaType::u32()),
                    SchemaValue::Option { inner: None },
                ),
                (
                    "glob",
                    SchemaType::option(SchemaType::string()),
                    SchemaValue::Option { inner: None },
                ),
                (
                    "limit",
                    SchemaType::option(SchemaType::u32()),
                    SchemaValue::Option { inner: None },
                ),
                (
                    "cursor",
                    SchemaType::option(SchemaType::string()),
                    SchemaValue::Option { inner: None },
                ),
            ])
        } else {
            filesystem_tool_input(vec![
                string_input("path", "workspace"),
                string_input("pattern", "text"),
                (
                    "mode",
                    SchemaType::option(SchemaType::string()),
                    SchemaValue::Option { inner: None },
                ),
                (
                    "max-depth",
                    SchemaType::option(SchemaType::u32()),
                    SchemaValue::Option { inner: None },
                ),
                (
                    "limit",
                    SchemaType::option(SchemaType::u32()),
                    SchemaValue::Option { inner: None },
                ),
                (
                    "cursor",
                    SchemaType::option(SchemaType::string()),
                    SchemaValue::Option { inner: None },
                ),
                (
                    "include-globs",
                    SchemaType::list(SchemaType::string()),
                    SchemaValue::List {
                        elements: Vec::new(),
                    },
                ),
                (
                    "exclude-globs",
                    SchemaType::list(SchemaType::string()),
                    SchemaValue::List {
                        elements: Vec::new(),
                    },
                ),
                bool_input("case-insensitive", false),
            ])
        };
        let denied = invoke_filesystem_tool(
            executor,
            &denied_worker.agent_id,
            denied_fingerprint,
            caller.clone(),
            definitions,
            tool_name,
            input,
        )
        .await
        .expect_err("filesystem-disabled tool activation must fail");
        assert!(
            matches!(
                denied.downcast_ref::<WorkerExecutorError>(),
                Some(WorkerExecutorError::Runtime { details })
                    if details.contains("filesystemAccess is denied")
            ),
            "filesystem-disabled '{tool_name}' must fail because its filesystem access is denied: {denied:?}"
        );
    }
    Ok(())
}

async fn exercise_guest_invoked_filesystem_tools(
    fixture: &ToolCallerFixture,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let provider = fixture.store_provider(deps, provider).await?;
    let mut deployment = provider.deployment(fixture.context.account_id, CALLER_AGENT_TYPE);
    set_filesystem_access(&mut deployment, ToolFilesystemAccess::Allowed);
    fixture.deploy(deployment);

    let evidence: Vec<String> = fixture
        .executor
        .invoke_and_await_agent(
            &fixture.caller,
            &agent_key!("ToolStreamingCaller", "filesystem-tools-guest"),
            "filesystem_tool_roundtrip",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(
        evidence,
        vec![
            "created",
            "14",
            "two\nthree",
            "2",
            "3",
            "none",
            "1",
            "14",
            "15",
            "workspace/guest-filesystem-tools/notes.txt:file:15:pages=5",
            "workspace/guest-filesystem-tools/notes.txt:2:TWO:matches=2:diagnostics=1:pages=3",
        ]
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn builtin_filesystem_tools_have_expected_behavior(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("filesystem_tools")] filesystem_tools: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = ToolCallerFixture::start(
        deps,
        last_unique_id,
        caller,
        TestExecutorOverrides::default(),
    )
    .await?;

    exercise_filesystem_tools(&fixture, deps, filesystem_tools).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn builtin_filesystem_discovery_reads_each_directory_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("filesystem_tools")] filesystem_tools: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = ToolCallerFixture::start(
        deps,
        last_unique_id,
        caller,
        TestExecutorOverrides::default(),
    )
    .await?;
    let provider = fixture.store_provider(deps, filesystem_tools).await?;
    let definitions = provider
        .metadata
        .tools
        .iter()
        .map(|definition| {
            let name = definition
                .name()
                .expect("filesystem tool has a root command");
            (ToolName::try_from(name).unwrap(), definition.clone())
        })
        .collect::<BTreeMap<_, _>>();
    let mut deployment = provider.deployment(fixture.context.account_id, CALLER_AGENT_TYPE);
    set_filesystem_access(&mut deployment, ToolFilesystemAccess::Allowed);
    fixture.deploy(deployment);
    let ToolCallerFixture {
        context,
        executor,
        caller: caller_component,
        ..
    } = fixture;
    let agent_id = agent_key!("ToolStreamingCaller", "filesystem-discovery");
    let worker_id = executor
        .start_agent(&caller_component.id, agent_id.clone())
        .await?;
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    let caller = callers::account(context.account_id);

    // One call lists or searches the whole flat directory, so its oplog growth must follow the
    // number of names, not the number of names squared.
    let mut growth = Vec::new();
    for count in [20usize, 40] {
        let directory = format!("workspace/discovery-cost-{count}");
        for index in 0..count {
            write_filesystem_tool_file(
                &executor,
                &worker_id.agent_id,
                fingerprint,
                caller.clone(),
                &definitions,
                format!("{directory}/{index:02}.txt"),
            )
            .await?;
        }
        let (ls, ls_growth) = invoke_filesystem_tool_measuring_oplog(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &definitions,
            "ls",
            ls_tool_input(&directory, None, None, Some(500)),
        )
        .await?;
        let (grep, grep_growth) = invoke_filesystem_tool_measuring_oplog(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &definitions,
            "grep",
            grep_tool_input(&directory, "x", None, &[]),
        )
        .await?;
        for (tool_name, result) in [("ls", &ls), ("grep", &grep)] {
            let (items, diagnostics, more) = discovery_result_parts(result)?;
            assert!(
                items.len() == count && diagnostics.is_empty() && !more,
                "{tool_name} did not return all {count} files in one call: {result:?}"
            );
        }
        eprintln!(
            "FILESYSTEM_DISCOVERY_COST names={count} ls_oplog_entries={ls_growth} grep_oplog_entries={grep_growth}"
        );
        growth.push((ls_growth, grep_growth));
    }
    let [(small_ls, small_grep), (large_ls, large_grep)] = growth.as_slice() else {
        anyhow::bail!("expected two measured directories");
    };
    assert!(
        large_ls * 2 < small_ls * 5,
        "ls oplog growth went from {small_ls} entries for 20 names to {large_ls} for 40 names"
    );
    assert!(
        large_grep * 2 < small_grep * 5,
        "grep oplog growth went from {small_grep} entries for 20 names to {large_grep} for 40 names"
    );

    // One call examines at most 16,384 directory entries. A walk that reads the directory again
    // for each name runs out of them after 126 of these 130 names.
    let directory = "workspace/discovery-budget";
    for index in 0..130 {
        write_filesystem_tool_file(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &definitions,
            format!("{directory}/{index:03}.txt"),
        )
        .await?;
    }
    let (ls, ls_all_growth) = invoke_filesystem_tool_measuring_oplog(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definitions,
        "ls",
        ls_tool_input(directory, None, None, Some(500)),
    )
    .await?;
    let (items, diagnostics, more) = discovery_result_parts(&ls)?;
    assert!(
        items.len() == 130 && diagnostics.is_empty() && !more,
        "ls did not return all 130 files in one call: {ls:?}"
    );
    let grep = invoke_filesystem_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definitions,
        "grep",
        grep_tool_input(directory, "x", None, &["*.none"]),
    )
    .await?;
    let (matches, diagnostics, more) = discovery_result_parts(&grep)?;
    assert!(
        matches.is_empty() && diagnostics.is_empty() && !more,
        "grep did not walk all 130 names in one call: {grep:?}"
    );

    // `ls` reads the size only of a file that it returns.
    let (ls, ls_one_growth) = invoke_filesystem_tool_measuring_oplog(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definitions,
        "ls",
        ls_tool_input(directory, None, Some("007.txt"), Some(500)),
    )
    .await?;
    let (items, diagnostics, more) = discovery_result_parts(&ls)?;
    assert!(
        items.len() == 1 && diagnostics.is_empty() && !more,
        "ls of one matching file returned {ls:?}"
    );
    assert!(
        ls_one_growth * 10 < ls_all_growth,
        "ls of 1 of 130 files grew the oplog by {ls_one_growth} entries, ls of all 130 by {ls_all_growth}"
    );

    // One call goes into `mid` and back to the listing of the root that it read before, and it
    // continues in the root after a subdirectory that it cannot read.
    executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "prepare_filesystem_limit_fixtures",
            data_value!(),
        )
        .await?;
    let root = "workspace/filesystem-tools";
    for path in ["mid/x.txt", "z.txt"] {
        write_filesystem_tool_file(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &definitions,
            format!("{root}/{path}"),
        )
        .await?;
    }
    let oversized = format!("{root}/oversized-directory");
    let tree = invoke_filesystem_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definitions,
        "ls",
        ls_tool_input(root, Some(2), None, Some(500)),
    )
    .await?;
    let entry = |path: &str, size: Option<u64>| SchemaValue::Record {
        fields: vec![
            SchemaValue::String(format!("{root}/{path}")),
            SchemaValue::Variant(match size {
                Some(size) => VariantValuePayload {
                    case: 0,
                    payload: Some(Box::new(SchemaValue::U64(size))),
                },
                None => VariantValuePayload {
                    case: 1,
                    payload: None,
                },
            }),
        ],
    };
    let (entries, diagnostics, more) = discovery_result_parts(&tree)?;
    assert!(!more, "ls did not finish the tree in one call: {tree:?}");
    assert_eq!(
        entries,
        [
            entry("bounded-read.txt", Some(1024 * 1024)),
            entry("mid", None),
            entry("mid/x.txt", Some(1)),
            entry("oversized-directory", None),
            entry("z.txt", Some(1)),
        ]
    );
    assert!(
        is_only_directory_too_large(diagnostics, &oversized),
        "ls diagnostics: {diagnostics:?}"
    );
    let tree_matches = invoke_filesystem_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definitions,
        "grep",
        grep_tool_input(root, "x", Some(2), &["mid/*.txt", "z.txt"]),
    )
    .await?;
    let line_match = |path: &str| SchemaValue::Record {
        fields: vec![
            SchemaValue::String(format!("{root}/{path}")),
            SchemaValue::U64(1),
            SchemaValue::String("x".to_string()),
            SchemaValue::Bool(false),
        ],
    };
    let (matches, diagnostics, more) = discovery_result_parts(&tree_matches)?;
    assert!(
        !more,
        "grep did not finish the tree in one call: {tree_matches:?}"
    );
    assert_eq!(matches, [line_match("mid/x.txt"), line_match("z.txt")]);
    assert!(
        is_only_directory_too_large(diagnostics, &oversized),
        "grep diagnostics: {diagnostics:?}"
    );

    // A replay runs each completed tool body again, and the body must claim the same durable
    // calls as when it was recorded.
    let executor = executor.restart(Teardown::Drop).await?;
    let replayed_tree = invoke_filesystem_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definitions,
        "ls",
        ls_tool_input(root, Some(2), None, Some(500)),
    )
    .await?;
    assert_eq!(replayed_tree, tree);
    Ok(())
}

async fn write_filesystem_tool_file(
    executor: &TestWorkerExecutor,
    worker_id: &AgentId,
    fingerprint: AgentFingerprint,
    caller: Caller,
    definitions: &BTreeMap<ToolName, golem_common::schema::tool::Tool>,
    path: String,
) -> anyhow::Result<()> {
    invoke_filesystem_tool_success(
        executor,
        worker_id,
        fingerprint,
        caller,
        definitions,
        "write-file",
        filesystem_tool_input(vec![
            string_input("path", &path),
            string_input("content", "x"),
            bool_input("create-parent-directories", true),
        ]),
    )
    .await?;
    Ok(())
}

fn ls_tool_input(
    path: &str,
    max_depth: Option<u32>,
    glob: Option<&str>,
    limit: Option<u32>,
) -> TypedSchemaValue {
    filesystem_tool_input(vec![
        string_input("path", path),
        {
            let (schema, value) = optional_u32(max_depth);
            ("max-depth", schema, value)
        },
        (
            "glob",
            SchemaType::option(SchemaType::string()),
            SchemaValue::Option {
                inner: glob.map(|glob| Box::new(SchemaValue::String(glob.to_string()))),
            },
        ),
        {
            let (schema, value) = optional_u32(limit);
            ("limit", schema, value)
        },
        (
            "cursor",
            SchemaType::option(SchemaType::string()),
            SchemaValue::Option { inner: None },
        ),
    ])
}

fn grep_tool_input(
    path: &str,
    pattern: &str,
    max_depth: Option<u32>,
    include_globs: &[&str],
) -> TypedSchemaValue {
    filesystem_tool_input(vec![
        string_input("path", path),
        string_input("pattern", pattern),
        (
            "mode",
            SchemaType::option(SchemaType::string()),
            SchemaValue::Option { inner: None },
        ),
        {
            let (schema, value) = optional_u32(max_depth);
            ("max-depth", schema, value)
        },
        {
            let (schema, value) = optional_u32(None);
            ("limit", schema, value)
        },
        (
            "cursor",
            SchemaType::option(SchemaType::string()),
            SchemaValue::Option { inner: None },
        ),
        (
            "include-globs",
            SchemaType::list(SchemaType::string()),
            SchemaValue::List {
                elements: include_globs
                    .iter()
                    .map(|glob| SchemaValue::String(glob.to_string()))
                    .collect(),
            },
        ),
        (
            "exclude-globs",
            SchemaType::list(SchemaType::string()),
            SchemaValue::List {
                elements: Vec::new(),
            },
        ),
        bool_input("case-insensitive", false),
    ])
}

/// Splits an `ls` or `grep` result into its items, its diagnostics, and whether it has a cursor.
fn discovery_result_parts(
    result: &SchemaValue,
) -> anyhow::Result<(&[SchemaValue], &[SchemaValue], bool)> {
    let SchemaValue::Record { fields } = result else {
        anyhow::bail!("discovery tool returned a non-record result: {result:?}");
    };
    let [
        SchemaValue::List { elements: items },
        SchemaValue::List {
            elements: diagnostics,
        },
        SchemaValue::Option { inner: cursor },
    ] = fields.as_slice()
    else {
        anyhow::bail!("discovery tool returned an unexpected result shape: {result:?}");
    };
    Ok((items, diagnostics, cursor.is_some()))
}

fn is_only_directory_too_large(diagnostics: &[SchemaValue], path: &str) -> bool {
    matches!(
        diagnostics,
        [SchemaValue::Record { fields }]
            if fields.first() == Some(&SchemaValue::String(path.to_string()))
                && matches!(fields.get(1), Some(SchemaValue::Enum { case: 4 }))
    )
}

async fn invoke_filesystem_tool_measuring_oplog(
    executor: &TestWorkerExecutor,
    worker_id: &AgentId,
    fingerprint: AgentFingerprint,
    caller: Caller,
    definitions: &BTreeMap<ToolName, golem_common::schema::tool::Tool>,
    tool_name: &str,
    input: TypedSchemaValue,
) -> anyhow::Result<(SchemaValue, usize)> {
    executor.commit_oplog(worker_id).await?;
    let start = executor
        .get_oplog(
            &OwnedAgentId::new(executor.context.default_environment_id, worker_id),
            OplogIndex::INITIAL,
        )
        .await?
        .last()
        .map_or(OplogIndex::INITIAL, |entry| entry.oplog_index.next());
    let result = invoke_filesystem_tool_success(
        executor,
        worker_id,
        fingerprint,
        caller,
        definitions,
        tool_name,
        input,
    )
    .await?;
    executor.commit_oplog(worker_id).await?;
    let growth = executor
        .get_oplog(
            &OwnedAgentId::new(executor.context.default_environment_id, worker_id),
            start,
        )
        .await?
        .len();
    Ok((result, growth))
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn builtin_node_recursive_rm_removes_typescript_output(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("javascript_tools")] javascript_tools: &PrecompiledComponent,
    #[tagged_as("typescript_tools")] typescript_tools: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = ToolCallerFixture::start(
        deps,
        last_unique_id,
        caller,
        TestExecutorOverrides::default(),
    )
    .await?;
    let mut deployment: Option<ToolDeploymentState> = None;
    for provider in [javascript_tools, typescript_tools] {
        let provider = fixture.store_provider(deps, provider).await?;
        let provider_deployment =
            ToolDeployment::new(fixture.context.account_id, &provider.component)
                .tools(provider.metadata.tools)
                .filesystem_access("capable-streaming", ToolFilesystemAccess::Allowed)
                .bound_to(CALLER_AGENT_TYPE)
                .build();
        if let Some(deployment) = &mut deployment {
            merge_deployment(deployment, provider_deployment);
        } else {
            deployment = Some(provider_deployment);
        }
    }
    let mut deployment = deployment.unwrap();
    set_filesystem_access(&mut deployment, ToolFilesystemAccess::Allowed);
    fixture.deploy(deployment);
    let ToolCallerFixture {
        executor,
        caller: caller_component,
        ..
    } = fixture;

    let mut failures = Vec::new();
    for (agent_name, remove) in [
        (
            "recursive-rm-sync",
            "fs.rmSync('candidate', { recursive: true, force: true }); verify();",
        ),
        (
            "recursive-rm-promises",
            "await require('node:fs/promises').rm('candidate', { recursive: true, force: true }); verify();",
        ),
    ] {
        let setup = invoke_cli_tool(
            &executor,
            &caller_component,
            agent_name,
            "node",
            "/workspace",
            vec![
                "-e",
                "const fs = require('node:fs'); fs.mkdirSync('src/nested', { recursive: true }); fs.writeFileSync('src/main.ts', 'export const main: number = 17;\\n'); fs.writeFileSync('src/nested/value.ts', 'export const value: number = 42;\\n');",
            ],
        )
        .await?;
        assert_eq!(setup.exit_code, 0, "setup: {setup:?}");

        let compilation = invoke_cli_tool(
            &executor,
            &caller_component,
            agent_name,
            "tsc",
            "/workspace",
            vec![
                "--pretty",
                "false",
                "--target",
                "es2022",
                "--module",
                "es2022",
                "--rootDir",
                "src",
                "--outDir",
                "candidate",
                "--noEmitOnError",
                "src/main.ts",
                "src/nested/value.ts",
            ],
        )
        .await?;
        assert_eq!(compilation.exit_code, 0, "compilation: {compilation:?}");

        let script = format!(
            r#"
const fs = require('node:fs');
const assert = require('node:assert/strict');
assert.equal(fs.readFileSync('candidate/main.js', 'utf8'), 'export const main = 17;\n');
assert.equal(fs.readFileSync('candidate/nested/value.js', 'utf8'), 'export const value = 42;\n');
console.log('compiled-output-readable');
function verify() {{
    assert.equal(fs.existsSync('candidate'), false);
    assert.equal(fs.readFileSync('src/nested/value.ts', 'utf8'), 'export const value: number = 42;\n');
    console.log('candidate-removed-source-preserved');
}}
{remove}
"#
        );
        let removal = invoke_cli_tool(
            &executor,
            &caller_component,
            agent_name,
            "node",
            "/workspace",
            vec!["-e", &script],
        )
        .await?;
        assert!(
            removal.stdout.starts_with(b"compiled-output-readable\n"),
            "output must be readable before removal: {removal:?}"
        );
        if removal.exit_code != 0
            || removal.stdout != b"compiled-output-readable\ncandidate-removed-source-preserved\n"
            || !removal.stderr.is_empty()
        {
            failures.push(format!("{agent_name}: {}", removal.describe()));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn builtin_node_eval_resolves_modules_from_working_directory(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("javascript_tools")] javascript_tools: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = ToolCallerFixture::start(
        deps,
        last_unique_id,
        caller,
        TestExecutorOverrides::default(),
    )
    .await?;
    let provider = fixture.store_provider(deps, javascript_tools).await?;
    let mut deployment = provider.deployment(fixture.context.account_id, CALLER_AGENT_TYPE);
    set_filesystem_access(&mut deployment, ToolFilesystemAccess::Allowed);
    fixture.deploy(deployment);
    let ToolCallerFixture {
        executor,
        caller: caller_component,
        ..
    } = fixture;

    let agent_name = "node-eval-resolution";
    let fixture_source = r#"
const fs = require('node:fs');
for (const [dir, value] of [['/workspace', 'workspace'], ['/workspace/project', 'project']]) {
  fs.mkdirSync(`${dir}/node_modules/probe-package`, { recursive: true });
  fs.writeFileSync(`${dir}/node_modules/probe-package/package.json`, JSON.stringify({ name: 'probe-package', main: 'main.js' }));
  fs.writeFileSync(`${dir}/node_modules/probe-package/main.js`, `module.exports = 'package:${value}';\n`);
  fs.writeFileSync(`${dir}/local.js`, `module.exports = 'local:${value}';\n`);
}
fs.writeFileSync('/workspace/project/entry.js', "console.log([require('probe-package'), require('./local.js')].join(','));\n");
"#;
    let fixture = invoke_cli_tool(
        &executor,
        &caller_component,
        agent_name,
        "node",
        "/workspace",
        vec!["-e", fixture_source],
    )
    .await?;
    assert_eq!(fixture.exit_code, 0, "fixture: {fixture:?}");

    let source = "console.log([require('probe-package'), require('./local'), require('node:path').basename(process.cwd())].join(','))";
    let mut failures = Vec::new();
    for (cwd, expected) in [
        (
            "/workspace",
            "package:workspace,local:workspace,workspace\n",
        ),
        (
            "/workspace/project",
            "package:project,local:project,project\n",
        ),
    ] {
        for flag in ["-e", "--eval"] {
            let result = invoke_cli_tool(
                &executor,
                &caller_component,
                agent_name,
                "node",
                cwd,
                vec![flag, source],
            )
            .await?;
            if result.exit_code != 0
                || result.stdout != expected.as_bytes()
                || !result.stderr.is_empty()
            {
                failures.push(format!("{flag} in {cwd}: {}", result.describe()));
            }
        }
    }
    for (cwd, source, expected) in [
        (
            "/workspace",
            "const require = 7; console.log(require)",
            "7\n",
        ),
        (
            "/workspace",
            "let require = 'shadowed'; console.log(require)",
            "shadowed\n",
        ),
        (
            "/workspace/project",
            "setTimeout(() => console.log(require('probe-package')), 20)",
            "package:project\n",
        ),
    ] {
        let result = invoke_cli_tool(
            &executor,
            &caller_component,
            agent_name,
            "node",
            cwd,
            vec!["-e", source],
        )
        .await?;
        if result.exit_code != 0
            || result.stdout != expected.as_bytes()
            || !result.stderr.is_empty()
        {
            failures.push(format!("{source:?} in {cwd}: {}", result.describe()));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));

    let file = invoke_cli_tool(
        &executor,
        &caller_component,
        agent_name,
        "node",
        "/workspace/project",
        vec!["entry.js"],
    )
    .await?;
    assert_eq!(file.exit_code, 0, "file: {file:?}");
    assert_eq!(file.stdout, b"package:project,local:project\n");
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn builtin_node_and_npx_run_typescript(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("javascript_tools")] javascript_tools: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = ToolCallerFixture::start(
        deps,
        last_unique_id,
        caller,
        TestExecutorOverrides::default(),
    )
    .await?;
    let provider = fixture.store_provider(deps, javascript_tools).await?;
    let mut deployment = provider.deployment(fixture.context.account_id, CALLER_AGENT_TYPE);
    set_filesystem_access(&mut deployment, ToolFilesystemAccess::Allowed);
    fixture.deploy(deployment);
    let ToolCallerFixture {
        executor,
        caller: caller_component,
        ..
    } = fixture;

    let agent_name = "node-typescript";
    let fixture_source = r##"
const fs = require('node:fs');
fs.mkdirSync('/workspace/plain', { recursive: true });
fs.mkdirSync('/workspace/installed/local-tsx', { recursive: true });
fs.writeFileSync('/workspace/plain/main.ts', [
  'enum Color { Red = "red" }',
  'const args: string[] = process.argv.slice(2);',
  'console.log(`${Color.Red}:${args.join(",")}`);',
  '',
].join('\n'));
fs.writeFileSync('/workspace/plain/main.mts', 'const value: number = await Promise.resolve(7);\nconsole.log(value);\n');
fs.writeFileSync('/workspace/installed/package.json', JSON.stringify({ name: 'installed', version: '1.0.0', private: true }));
fs.writeFileSync('/workspace/installed/main.ts', 'console.log("unused");\n');
fs.writeFileSync('/workspace/installed/local-tsx/package.json', JSON.stringify({
  name: 'tsx',
  version: '0.0.0-fixture',
  bin: { tsx: 'cli.js' }
}));
fs.writeFileSync(
  '/workspace/installed/local-tsx/cli.js',
  "#!/usr/bin/env node\nconsole.log('installed-tsx:' + process.argv.slice(2).join(','));\n",
  { mode: 0o755 }
);
"##;
    let fixture = invoke_cli_tool(
        &executor,
        &caller_component,
        agent_name,
        "node",
        "/workspace",
        vec!["-e", fixture_source],
    )
    .await?;
    assert_eq!(fixture.exit_code, 0, "fixture: {fixture:?}");
    let install = invoke_cli_tool(
        &executor,
        &caller_component,
        agent_name,
        "npm",
        "/workspace/installed",
        vec![
            "install",
            "./local-tsx",
            "--offline",
            "--ignore-scripts",
            "--no-package-lock",
            "--no-audit",
            "--no-fund",
        ],
    )
    .await?;
    assert_eq!(
        install.exit_code,
        0,
        "npm install stderr: {}",
        String::from_utf8_lossy(&install.stderr)
    );

    let typed_eval = "enum E { A = 'typed' } const parts: string[] = [E.A, 'eval']; console.log(parts.join('-'))";
    let typed_eval_with_return = "const n: number = await Promise.resolve(1); if (n) { console.log('early'); return } console.log('late')";
    // (tool, cwd, args, exit code, stdout, stderr)
    type Case<'a> = (&'a str, &'a str, Vec<&'a str>, i32, &'a str, &'a str);
    let cases: Vec<Case> = vec![
        (
            "node",
            "/workspace/plain",
            vec!["main.ts", "a", "b"],
            0,
            "red:a,b\n",
            "",
        ),
        ("node", "/workspace/plain", vec!["main.mts"], 0, "7\n", ""),
        (
            "node",
            "/workspace/plain",
            vec!["--experimental-strip-types", "--no-warnings", "main.ts"],
            0,
            "red:\n",
            "",
        ),
        (
            "node",
            "/workspace",
            vec!["-e", typed_eval],
            0,
            "typed-eval\n",
            "",
        ),
        (
            "node",
            "/workspace",
            vec!["--input-type=commonjs-typescript", "-e", typed_eval],
            0,
            "typed-eval\n",
            "",
        ),
        (
            "node",
            "/workspace",
            vec!["-e", typed_eval_with_return],
            0,
            "early\n",
            "",
        ),
        (
            "npx",
            "/workspace/plain",
            vec!["tsx", "main.ts", "x"],
            0,
            "red:x\n",
            "",
        ),
        (
            "npx",
            "/workspace/plain",
            vec!["-y", "tsx", "-e", typed_eval],
            0,
            "typed-eval\n",
            "",
        ),
        (
            "npx",
            "/workspace/plain",
            vec!["ts-node", "main.ts"],
            0,
            "red:\n",
            "npx ts-node (golem built-in): type checking is skipped; use the tsc tool to type-check.\n",
        ),
        (
            "npx",
            "/workspace/plain",
            vec!["ts-node", "-e", typed_eval, "--transpile-only"],
            0,
            "typed-eval\n",
            "npx ts-node (golem built-in): type checking is skipped; use the tsc tool to type-check.\n",
        ),
        (
            "npx",
            "/workspace/installed",
            vec!["--no-install", "tsx", "main.ts"],
            0,
            "installed-tsx:main.ts\n",
            "",
        ),
    ];
    let mut failures = Vec::new();
    for (tool, cwd, args, exit_code, stdout, stderr) in cases {
        let result = invoke_cli_tool(
            &executor,
            &caller_component,
            agent_name,
            tool,
            cwd,
            args.clone(),
        )
        .await?;
        if result.exit_code != exit_code
            || result.stdout != stdout.as_bytes()
            || result.stderr != stderr.as_bytes()
        {
            failures.push(format!("{tool} {args:?} in {cwd}: {}", result.describe()));
        }
    }

    // A SyntaxError thrown while the program runs must not rerun the source as TypeScript.
    let runtime_syntax_error = invoke_cli_tool(
        &executor,
        &caller_component,
        agent_name,
        "node",
        "/workspace/plain",
        vec!["-e", "console.log('once'); JSON.parse('{')"],
    )
    .await?;
    if runtime_syntax_error.exit_code != 1
        || runtime_syntax_error.stdout != b"once\n"
        || !String::from_utf8_lossy(&runtime_syntax_error.stderr).contains("SyntaxError")
    {
        failures.push(format!("runtime SyntaxError: {runtime_syntax_error:?}"));
    }

    let failing: Vec<(&str, Vec<&str>, i32, &str)> = vec![
        (
            "node",
            vec!["--watch", "main.ts"],
            9,
            "node: bad option: --watch\n",
        ),
        (
            "node",
            vec!["--input-type=module", "-e", "console.log(1)"],
            9,
            "write the code to a .mjs file",
        ),
        (
            "npx",
            vec!["tsx", "--watch", "main.ts"],
            1,
            "npm install -D tsx",
        ),
    ];
    for (tool, args, exit_code, stderr) in failing {
        let result = invoke_cli_tool(
            &executor,
            &caller_component,
            agent_name,
            tool,
            "/workspace/plain",
            args.clone(),
        )
        .await?;
        let actual = String::from_utf8_lossy(&result.stderr);
        if result.exit_code != exit_code || !actual.contains(stderr) || !result.stdout.is_empty() {
            failures.push(format!(
                "{tool} {args:?}: exit {}; stdout: {}; stderr: {actual}",
                result.exit_code,
                String::from_utf8_lossy(&result.stdout),
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn typescript_guest_recursive_rm_removes_tool_created_output(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_ts_caller")] caller: &PrecompiledComponent,
    #[tagged_as("typescript_tools")] typescript_tools: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = ToolCallerFixture::start(
        deps,
        last_unique_id,
        caller,
        TestExecutorOverrides::default(),
    )
    .await?;
    let provider = fixture.store_provider(deps, typescript_tools).await?;
    let mut deployment = provider.deployment(fixture.context.account_id, "TsToolStreamingCaller");
    set_filesystem_access(&mut deployment, ToolFilesystemAccess::Allowed);
    fixture.deploy(deployment);
    let ToolCallerFixture {
        executor,
        caller: caller_component,
        ..
    } = fixture;
    let mut failures = Vec::new();
    for promises in [false, true] {
        let result = executor
            .invoke_and_await_agent(
                &caller_component,
                &agent_key!("TsToolStreamingCaller", format!("guest-rm-{promises}")),
                "recursiveRmToolOutput",
                data_value!(promises),
            )
            .await?
            .into_typed::<Result<String, String>>()?;
        if result != Ok("removed-output-source-preserved-recompiled".to_string()) {
            failures.push(format!("promises={promises}: {result:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

/// Node exits once only unreferenced timers remain. An HTTP response keeps the body alive until
/// the interval's internal clock read completes, then the runtime cancels the pending wait.
/// The next rebuild of the owner replays the completed body with that cancelled wait.
#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn builtin_node_unreferenced_timer_is_replayed_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("javascript_tools")] javascript_tools: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = ToolCallerFixture::start(
        deps,
        last_unique_id,
        caller,
        TestExecutorOverrides::default(),
    )
    .await?;
    let provider = fixture.store_provider(deps, javascript_tools).await?;
    let mut deployment = provider.deployment(fixture.context.account_id, CALLER_AGENT_TYPE);
    set_filesystem_access(&mut deployment, ToolFilesystemAccess::Allowed);
    fixture.deploy(deployment);
    let ToolCallerFixture {
        executor,
        caller: caller_component,
        ..
    } = fixture;
    let agent_name = "node-unreferenced-timer";
    let worker_id = executor
        .start_agent(
            &caller_component.id,
            agent_key!("ToolStreamingCaller", agent_name),
        )
        .await?;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let script = format!(
        "setInterval(() => {{}}, 60_000).unref(); await fetch('http://{address}/'); console.log('done')"
    );
    let release_after_clock_read = async {
        let (connection, _) = listener.accept().await?;
        let mut connection = BufReader::new(connection);
        loop {
            let mut line = String::new();
            anyhow::ensure!(
                connection.read_line(&mut line).await? != 0,
                "HTTP request ended early"
            );
            if line == "\r\n" {
                break;
            }
        }
        executor
            .wait_for_committed_oplog(
                &worker_id,
                SETTLE_TIMEOUT,
                "the interval's clock read to complete",
                |entries| {
                    entries.iter().any(|read| {
                        let PublicOplogEntry::Start(start) = &read.entry else {
                            return false;
                        };
                        start.function_name.ends_with("monotonic-clock::now")
                            && entries.iter().any(|wait| {
                                Some(wait.oplog_index) == start.parent_start_index
                                    && matches!(&wait.entry, PublicOplogEntry::Start(start)
                                if start.function_name.ends_with("monotonic-clock::wait-for"))
                            })
                            && entries.iter().any(|entry| {
                                matches!(&entry.entry, PublicOplogEntry::End(end)
                            if end.start_index == read.oplog_index)
                            })
                    })
                },
            )
            .await?;
        connection
            .get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await?;
        Ok::<_, anyhow::Error>(())
    };
    let invocation = invoke_cli_tool(
        &executor,
        &caller_component,
        agent_name,
        "node",
        "/workspace",
        vec!["-e", &script],
    );
    let (unreferenced, ()) = tokio::try_join!(invocation, async {
        within(
            SETTLE_TIMEOUT,
            "the interval's clock read to complete",
            release_after_clock_read,
        )
        .await?
    })?;
    drop(listener);
    assert_eq!(unreferenced.exit_code, 0, "{unreferenced:?}");
    assert_eq!(unreferenced.stdout, b"done\n");
    assert!(unreferenced.stderr.is_empty());

    let oplog = executor.committed_oplog(&worker_id).await?;
    let terminal_of = |start: OplogIndex| {
        oplog.iter().find_map(|entry| match &entry.entry {
            PublicOplogEntry::End(end) if end.start_index == start => Some("End"),
            PublicOplogEntry::Cancelled(cancelled) if cancelled.start_index == start => {
                Some("Cancelled")
            }
            _ => None,
        })
    };
    let waits = oplog
        .iter()
        .filter(|wait| {
            matches!(&wait.entry, PublicOplogEntry::Start(start)
                if start.function_name.ends_with("monotonic-clock::wait-for"))
        })
        .map(|wait| {
            let reads = oplog
                .iter()
                .filter(|read| {
                    matches!(&read.entry, PublicOplogEntry::Start(start)
                        if start.parent_start_index == Some(wait.oplog_index))
                })
                .map(|read| terminal_of(read.oplog_index))
                .collect::<Vec<_>>();
            (terminal_of(wait.oplog_index), reads)
        })
        .collect::<Vec<_>>();
    assert!(
        waits.contains(&(Some("Cancelled"), vec![Some("End")])),
        "the body must cancel the wait of its unreferenced interval after the wait's clock read: {waits:?}"
    );

    let executor = executor.restart(Teardown::Drop).await?;
    let next = tokio::time::timeout(
        Duration::from_secs(120),
        invoke_cli_tool(
            &executor,
            &caller_component,
            agent_name,
            "node",
            "/workspace",
            vec!["-e", "console.log('replayed')"],
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("waited 120 s for the call after the restart"))??;
    assert_eq!(next.exit_code, 0, "{next:?}");
    assert_eq!(next.stdout, b"replayed\n");
    assert!(next.stderr.is_empty());
    assert_ne!(
        executor.get_worker_metadata(&worker_id).await?.status,
        AgentStatus::Failed
    );
    let errors = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .filter(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
        .collect::<Vec<_>>();
    assert!(
        errors.is_empty(),
        "the replay of the earlier body must not fail: {errors:?}"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("10m")]
async fn builtin_javascript_and_typescript_tools_run_in_sidecars_and_reconstruct_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("javascript_tools")] javascript_tools: &PrecompiledComponent,
    #[tagged_as("typescript_tools")] typescript_tools: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = ToolCallerFixture::start(
        deps,
        last_unique_id,
        caller,
        TestExecutorOverrides::default(),
    )
    .await?;
    check_cli_versions(&fixture, deps, javascript_tools, typescript_tools).await?;
    check_js_ts_behaviour(&fixture, deps, javascript_tools, typescript_tools).await?;
    let executor = fixture.executor.restart(Teardown::Drop).await?;
    check_reconstruction_after_restart(&executor, &fixture.caller).await?;
    Ok(())
}

/// Deploys each JavaScript and TypeScript tool alone and checks its `--version` output.
async fn check_cli_versions(
    fixture: &ToolCallerFixture,
    deps: &WorkerExecutorTestDependencies,
    javascript_tools: &PrecompiledComponent,
    typescript_tools: &PrecompiledComponent,
) -> anyhow::Result<()> {
    for (provider, tool, version, stdout) in [
        (javascript_tools, "node", "", ""),
        (javascript_tools, "npm", "10.9.9", "10.9.9\n"),
        (javascript_tools, "npx", "10.9.9", "10.9.9\n"),
        (typescript_tools, "tsc", "5.9.2", "Version 5.9.2\n"),
    ] {
        invoke_cli_tool_version(fixture, deps, provider, tool, version, stdout).await?;
    }
    Ok(())
}

/// Deploys the JavaScript and TypeScript tools together and runs node, npm, npx and tsc as the
/// `js-ts-behavior` agent and others.
async fn check_js_ts_behaviour(
    fixture: &ToolCallerFixture,
    deps: &WorkerExecutorTestDependencies,
    javascript_tools: &PrecompiledComponent,
    typescript_tools: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let javascript = fixture.store_provider(deps, javascript_tools).await?;
    let typescript = fixture.store_provider(deps, typescript_tools).await?;
    // A shell passes its current directory through PWD, so every tool starts where a script is.
    for tool in javascript
        .metadata
        .tools
        .iter()
        .chain(&typescript.metadata.tools)
    {
        let cwd = tool.commands.nodes[0]
            .body
            .as_ref()
            .and_then(|body| body.options.iter().find(|option| option.long == "cwd"));
        assert_eq!(
            cwd.and_then(|option| option.env_var.as_deref()),
            Some("PWD"),
            "{:?}",
            tool.name()
        );
    }
    let mut deployment = javascript.deployment(fixture.context.account_id, CALLER_AGENT_TYPE);
    merge_deployment(
        &mut deployment,
        typescript.deployment(fixture.context.account_id, CALLER_AGENT_TYPE),
    );
    set_filesystem_access(&mut deployment, ToolFilesystemAccess::Allowed);
    fixture.deploy(deployment);
    let executor = &fixture.executor;
    let caller_component = &fixture.caller;

    let delayed_output = invoke_cli_tool(
        executor,
        caller_component,
        "node-delayed-output",
        "node",
        "/workspace",
        vec!["-e", "setTimeout(() => console.log('late'), 20)"],
    )
    .await?;
    assert_eq!(delayed_output.exit_code, 0);
    assert_eq!(delayed_output.stdout, b"late\n");
    assert!(delayed_output.stderr.is_empty());

    let immediate_exit = invoke_cli_tool(
        executor,
        caller_component,
        "node-immediate-exit",
        "node",
        "/workspace",
        vec!["-e", "process.exit(7); console.log('unexpected')"],
    )
    .await?;
    assert_eq!(immediate_exit.exit_code, 7);
    assert!(immediate_exit.stdout.is_empty());
    assert!(immediate_exit.stderr.is_empty());

    let behavior_agent = "js-ts-behavior";
    let npm_init = invoke_cli_tool(
        executor,
        caller_component,
        behavior_agent,
        "npm",
        "/workspace",
        vec!["init", "-y", "--init-version=0.1.0"],
    )
    .await?;
    assert_eq!(
        npm_init.exit_code,
        0,
        "npm init stderr: {}",
        String::from_utf8_lossy(&npm_init.stderr)
    );
    let initialized = invoke_cli_tool(
        executor,
        caller_component,
        behavior_agent,
        "node",
        "/workspace",
        vec![
            "-e",
            "const m = JSON.parse(require('node:fs').readFileSync('package.json', 'utf8')); console.log([m.name, m.version, m.license, m.main].join(','))",
        ],
    )
    .await?;
    assert_eq!(initialized.exit_code, 0);
    assert_eq!(initialized.stdout, b"workspace,0.1.0,ISC,index.js\n");

    let fixture_source = r##"
const fs = require('node:fs');
fs.mkdirSync('local-pkg', { recursive: true });
fs.writeFileSync('package.json', JSON.stringify({
  name: 'builtin-tools-fixture',
  version: '1.0.0',
  private: true,
  scripts: { probe: "node -e \"console.log('npm-script-ok')\"" }
}));
fs.writeFileSync('local-pkg/package.json', JSON.stringify({
  name: 'local-tool',
  version: '1.0.0',
  bin: { 'local-tool': 'cli.js' }
}));
fs.writeFileSync(
  'local-pkg/cli.js',
  "#!/usr/bin/env node\nconsole.log('npx:' + process.argv.slice(2).join(','));\n",
  { mode: 0o755 }
);
fs.writeFileSync('valid.ts', 'const value: number = 42;\nconsole.log(value);\n');
fs.writeFileSync('invalid.ts', 'const value: number = "wrong";\n');
"##;
    let fixture = invoke_cli_tool(
        executor,
        caller_component,
        behavior_agent,
        "node",
        "/workspace",
        vec!["-e", fixture_source],
    )
    .await?;
    assert_eq!(
        fixture.exit_code,
        0,
        "fixture stdout: {}; stderr: {}",
        String::from_utf8_lossy(&fixture.stdout),
        String::from_utf8_lossy(&fixture.stderr)
    );
    assert!(fixture.stdout.is_empty());
    assert!(fixture.stderr.is_empty());

    let npm_install = invoke_cli_tool(
        executor,
        caller_component,
        behavior_agent,
        "npm",
        "/workspace",
        vec![
            "install",
            "./local-pkg",
            "--offline",
            "--ignore-scripts",
            "--no-package-lock",
            "--no-audit",
            "--no-fund",
        ],
    )
    .await?;
    assert_eq!(
        npm_install.exit_code,
        0,
        "npm install stderr: {}",
        String::from_utf8_lossy(&npm_install.stderr)
    );

    let npm_script = invoke_cli_tool(
        executor,
        caller_component,
        behavior_agent,
        "npm",
        "/workspace",
        vec!["run", "probe"],
    )
    .await?;
    assert_eq!(npm_script.exit_code, 0);
    assert!(String::from_utf8(npm_script.stdout)?.contains("npm-script-ok"));
    assert!(npm_script.stderr.is_empty());

    let npm_invalid = invoke_cli_tool(
        executor,
        caller_component,
        behavior_agent,
        "npm",
        "/workspace",
        vec!["not-a-real-npm-command"],
    )
    .await?;
    assert_eq!(npm_invalid.exit_code, 1);
    assert!(String::from_utf8(npm_invalid.stdout)?.contains("Unknown command"));

    // A registry request goes through npm's agent, whose ignored createConnection hook makes the
    // runtime emit a transport warning that the npm tool keeps out of its output. The runtime warns
    // once per instance, so the request runs in an owner that has made no registry request yet.
    let registry = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let registry_url = format!("http://127.0.0.1:{}/", registry.local_addr()?.port());
    let registry_server = tokio::spawn(async move {
        axum::serve(
            registry,
            Router::new().route("/-/ping", get(|| async { "{}" })),
        )
        .await
    });
    let npm_ping = invoke_cli_tool(
        executor,
        caller_component,
        "js-ts-npm-registry",
        "npm",
        "/workspace",
        vec!["ping", "--registry", &registry_url],
    )
    .await?;
    registry_server.abort();
    let npm_ping_stderr = String::from_utf8(npm_ping.stderr)?;
    assert_eq!(npm_ping.exit_code, 0, "npm ping stderr: {npm_ping_stderr}");
    assert!(
        !npm_ping_stderr.contains("WASM_RQUICKJS_HTTP_AGENT_TRANSPORT"),
        "{npm_ping_stderr}"
    );

    exercise_npm_lifecycle_completion(executor, caller_component).await?;

    let npx = invoke_cli_tool(
        executor,
        caller_component,
        behavior_agent,
        "npx",
        "/workspace",
        vec!["--no-install", "local-tool", "one", "two"],
    )
    .await?;
    assert_eq!(npx.exit_code, 0);
    assert_eq!(npx.stdout, b"npx:one,two\n");
    assert!(npx.stderr.is_empty());

    let tsc_success = invoke_cli_tool(
        executor,
        caller_component,
        behavior_agent,
        "tsc",
        "/workspace",
        vec![
            "--pretty", "false", "--target", "es2022", "--module", "commonjs", "--outDir", "dist",
            "valid.ts",
        ],
    )
    .await?;
    assert_eq!(
        tsc_success.exit_code,
        0,
        "tsc stderr: {}",
        String::from_utf8_lossy(&tsc_success.stderr)
    );
    assert!(tsc_success.stdout.is_empty());

    let tsc_failure = invoke_cli_tool(
        executor,
        caller_component,
        behavior_agent,
        "tsc",
        "/workspace",
        vec!["--pretty", "false", "--noEmit", "invalid.ts"],
    )
    .await?;
    assert_ne!(tsc_failure.exit_code, 0);
    assert!(String::from_utf8(tsc_failure.stdout)?.contains("error TS2322"));

    // The inspector facade completes synchronously. The compiler must stop at
    // its first exit instead of falling through to parse build flags again.
    let tsc_build_config = invoke_cli_tool(
        executor,
        caller_component,
        behavior_agent,
        "node",
        "/workspace",
        vec![
            "-e",
            "require('node:fs').writeFileSync('tsconfig.json', JSON.stringify({compilerOptions:{skipLibCheck:true,outDir:'build'},files:['valid.ts']}))",
        ],
    )
    .await?;
    assert_eq!(tsc_build_config.exit_code, 0);
    let tsc_build = invoke_cli_tool(
        executor,
        caller_component,
        behavior_agent,
        "tsc",
        "/workspace",
        vec![
            "--build",
            "--generateCpuProfile",
            "profile.json",
            "--pretty",
            "false",
        ],
    )
    .await?;
    assert_eq!(tsc_build.exit_code, 0);
    assert!(tsc_build.stdout.is_empty());
    assert!(tsc_build.stderr.is_empty());

    // Each invocation evaluates a fresh compiler, so incremental builds rely only on the build
    // information and output timestamps persisted by earlier invocations.
    let tsc_build_unchanged = invoke_cli_tool(
        executor,
        caller_component,
        behavior_agent,
        "tsc",
        "/workspace",
        vec![
            "--build",
            "--verbose",
            "--listEmittedFiles",
            "--pretty",
            "false",
        ],
    )
    .await?;
    let tsc_build_unchanged_stdout = String::from_utf8(tsc_build_unchanged.stdout)?;
    assert_eq!(tsc_build_unchanged.exit_code, 0);
    assert!(
        tsc_build_unchanged_stdout.contains("is up to date"),
        "{tsc_build_unchanged_stdout}"
    );
    assert!(
        !tsc_build_unchanged_stdout.contains("TSFILE:"),
        "{tsc_build_unchanged_stdout}"
    );
    let tsc_source_change = invoke_cli_tool(
        executor,
        caller_component,
        behavior_agent,
        "node",
        "/workspace",
        vec![
            "-e",
            "require('node:fs').appendFileSync('valid.ts', 'export const changed = true;\\n')",
        ],
    )
    .await?;
    assert_eq!(tsc_source_change.exit_code, 0);
    let tsc_build_changed = invoke_cli_tool(
        executor,
        caller_component,
        behavior_agent,
        "tsc",
        "/workspace",
        vec![
            "--build",
            "--verbose",
            "--listEmittedFiles",
            "--pretty",
            "false",
        ],
    )
    .await?;
    let tsc_build_changed_stdout = String::from_utf8(tsc_build_changed.stdout)?;
    assert_eq!(tsc_build_changed.exit_code, 0);
    assert!(
        tsc_build_changed_stdout.contains("is out of date"),
        "{tsc_build_changed_stdout}"
    );
    assert!(
        tsc_build_changed_stdout.contains("TSFILE: /workspace/build/valid.js"),
        "{tsc_build_changed_stdout}"
    );

    Ok(())
}

/// Reconstructs `js-ts-behavior` on a restarted executor and reads the compiled output.
async fn check_reconstruction_after_restart(
    executor: &TestWorkerExecutor,
    caller_component: &ComponentDto,
) -> anyhow::Result<()> {
    let behavior_agent = "js-ts-behavior";
    let reconstructed = invoke_cli_tool(
        executor,
        caller_component,
        behavior_agent,
        "node",
        "/workspace",
        vec![
            "-e",
            "const fs = require('node:fs'); console.log(fs.readFileSync('dist/valid.js', 'utf8').includes('const value = 42'))",
        ],
    )
    .await?;
    assert_eq!(reconstructed.exit_code, 0);
    assert_eq!(reconstructed.stdout, b"true\n");
    assert!(reconstructed.stderr.is_empty());
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn filesystem_tools_work_through_guest_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("filesystem_tools")] filesystem_tools: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = ToolCallerFixture::start(
        deps,
        last_unique_id,
        caller,
        TestExecutorOverrides::default(),
    )
    .await?;

    exercise_guest_invoked_filesystem_tools(&fixture, deps, filesystem_tools).await?;
    Ok(())
}
