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

//! The private directories of a tool invocation, and their removal after the invocation ends.

use super::support::{
    ENTITY_INVOKE_FN, RESTART_CALL_TIMEOUT, RustProviderFixture, assert_no_error_entries,
};
use super::*;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::oplog::OplogErrorKind;
use golem_common::schema::IntoSchema;
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::filesystem_snapshot_testing::with_snapshot_store;
use golem_worker_executor::services::golem_config::{
    FilesystemSnapshotUploadConfig, FilesystemStorageMode, GolemConfig, SnapshotPolicy,
};
use golem_worker_executor_test_utils::Teardown;
use std::path::{Path, PathBuf};
use test_r::test;

/// The agent type that runs file steps itself and in calls of the tool `file-probe`. The steps
/// are described in `file_steps.rs` of the provider component.
const PROBE_AGENT_TYPE: &str = "FileProbeCaller";

/// A recovery from a snapshot would not replay the tools before it.
fn without_snapshots(config: &mut GolemConfig) {
    config.oplog.default_snapshotting = SnapshotPolicy::Disabled;
}

/// An agent of [`PROBE_AGENT_TYPE`], and the server for the `hold` steps of both components.
struct FileProbe {
    fixture: RustProviderFixture,
    holds: PromiseCheckpointServer,
    agent: ParsedAgentKey,
    worker: OwnedAgentId,
}

impl FileProbe {
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        provider: &PrecompiledComponent,
        caller: &PrecompiledComponent,
        access: ToolFilesystemAccess,
    ) -> anyhow::Result<Self> {
        let overrides = TestExecutorOverrides::configured(without_snapshots);
        Self::start_with(deps, last_unique_id, provider, caller, access, overrides).await
    }

    async fn start_with(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        provider: &PrecompiledComponent,
        caller: &PrecompiledComponent,
        access: ToolFilesystemAccess,
        mut overrides: TestExecutorOverrides,
    ) -> anyhow::Result<Self> {
        // A `hold` step must not suspend the agent: the test then waits for a replay of its tools.
        let configure = overrides.configure.take();
        overrides.configure = Some(Arc::new(move |config| {
            if let Some(configure) = &configure {
                configure(config);
            }
            config.suspend.wait_suspend_grace = Duration::from_secs(600);
        }));
        let fixture =
            RustProviderFixture::start(deps, last_unique_id, provider, caller, overrides).await?;
        fixture.deploy(probe_deployment(&fixture, access));
        let holds = PromiseCheckpointServer::start().await?;
        let agent = agent_key!(PROBE_AGENT_TYPE, "file-probe");
        let env = holds
            .agent_env("PROVIDER")
            .into_iter()
            .chain(holds.agent_env("CALLER"))
            .chain([("TMPDIR".to_string(), "/of-the-agent".to_string())])
            .collect();
        let worker = fixture
            .executor
            .start_agent_with(&fixture.caller.id, agent.clone(), env, Vec::new())
            .await?;
        Ok(Self {
            fixture,
            holds,
            agent,
            worker,
        })
    }

    fn executor(&self) -> &TestWorkerExecutor {
        &self.fixture.executor
    }

    /// The outcomes of `script`, run by the agent itself.
    async fn in_agent(&self, script: &str) -> anyhow::Result<String> {
        self.result_in_agent(&IdempotencyKey::fresh(), script).await
    }

    /// Starts `script` in the agent itself.
    async fn start_in_agent(&self, key: &IdempotencyKey, script: &str) -> anyhow::Result<()> {
        self.executor()
            .invoke_agent_with_key(
                &self.fixture.caller,
                &self.agent,
                key,
                "run_here",
                data_value!(script),
            )
            .await
    }

    /// The outcomes of `script`, which the agent runs once for `key`.
    async fn result_in_agent(&self, key: &IdempotencyKey, script: &str) -> anyhow::Result<String> {
        within(
            RESTART_CALL_TIMEOUT,
            "the steps of the agent",
            self.executor().invoke_and_await_agent_with_key(
                &self.fixture.caller,
                &self.agent,
                key,
                "run_here",
                data_value!(script),
            ),
        )
        .await??
        .into_typed()
    }

    /// The outcomes of `script`, run in one call of the tool.
    async fn in_tool(&self, script: &str) -> anyhow::Result<String> {
        let key = IdempotencyKey::fresh();
        self.start_tools(&key, &[script]).await?;
        Ok(self.tools(&key, &[script]).await?.remove(0))
    }

    /// Starts one call of the tool for each script, all at once.
    async fn start_tools(&self, key: &IdempotencyKey, scripts: &[&str]) -> anyhow::Result<()> {
        self.executor()
            .invoke_agent_with_key(
                &self.fixture.caller,
                &self.agent,
                key,
                "run_in_tools",
                data_value!(owned(scripts)),
            )
            .await
    }

    /// The outcomes of the calls that [`Self::start_tools`] started with `key`.
    async fn tools(&self, key: &IdempotencyKey, scripts: &[&str]) -> anyhow::Result<Vec<String>> {
        within(
            RESTART_CALL_TIMEOUT,
            "the calls of the tool",
            self.executor().invoke_and_await_agent_with_key(
                &self.fixture.caller,
                &self.agent,
                key,
                "run_in_tools",
                data_value!(owned(scripts)),
            ),
        )
        .await??
        .into_typed()
    }

    /// Waits until each of `names` holds. The order of their arrival does not matter.
    async fn reach(&mut self, names: &[&str]) -> anyhow::Result<HashMap<String, OplogIndex>> {
        let mut held = HashMap::new();
        while held.len() < names.len() {
            let hold = within(SETTLE_TIMEOUT, "the held steps", self.holds.recv())
                .await?
                .ok_or_else(|| anyhow::anyhow!("the checkpoint server stopped"))?;
            anyhow::ensure!(names.contains(&hold.name.as_str()), "unexpected {hold:?}");
            held.insert(hold.name, hold.oplog_index);
        }
        Ok(held)
    }

    async fn release(&self, hold: OplogIndex) -> anyhow::Result<()> {
        self.executor()
            .complete_promise_at(&self.worker, hold)
            .await?;
        Ok(())
    }

    async fn restart(&mut self) -> anyhow::Result<()> {
        self.fixture.executor = self
            .fixture
            .executor
            .clone()
            .restart(Teardown::Drop)
            .await?;
        Ok(())
    }

    async fn oplog(&self) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        self.executor()
            .get_oplog(&self.worker, OplogIndex::INITIAL)
            .await
    }
}

fn probe_deployment(
    fixture: &RustProviderFixture,
    access: ToolFilesystemAccess,
) -> ToolDeploymentState {
    let mut deployment = fixture.provider_deployment_bound_to(PROBE_AGENT_TYPE);
    for tool in deployment.registered_tools.values_mut() {
        tool.registration.configuration.binding.filesystem_access = access;
    }
    deployment
}

fn owned(scripts: &[&str]) -> Vec<String> {
    scripts.iter().map(ToString::to_string).collect()
}

/// The places where the private directories of the tool call at `start` were removed.
fn removals(oplog: &[PublicOplogEntryWithIndex], start: OplogIndex) -> Vec<OplogIndex> {
    oplog
        .iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::FilesystemOrderingPoint(params) if params.anchor == start
            )
        })
        .map(|entry| entry.oplog_index)
        .collect()
}

/// The removals of each tool call, in the order in which the calls started.
fn removals_of_calls(oplog: &[PublicOplogEntryWithIndex]) -> Vec<Vec<OplogIndex>> {
    oplog
        .starts_of(ENTITY_INVOKE_FN)
        .iter()
        .map(|start| removals(oplog, start.oplog_index))
        .collect()
}

/// The errors that the retry policy of the invocation counts.
fn counted_errors(oplog: &[PublicOplogEntryWithIndex]) -> usize {
    oplog.count_of(|entry| {
        matches!(entry, PublicOplogEntry::Error(error) if error.retry_policy_state.is_some())
    })
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn overlapping_calls_of_a_tool_have_their_own_private_directories(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut probe = FileProbe::start(
        deps,
        last_unique_id,
        provider,
        caller,
        ToolFilesystemAccess::Allowed,
    )
    .await?;
    for parent in ["tmp", "etc", "mnt"] {
        let script = format!(
            "mkdir /{parent}; mkdir /{parent}/file-probe; write /{parent}/file-probe/hidden agent"
        );
        assert_eq!(probe.in_agent(&script).await?, "ok;ok;ok");
    }
    assert_eq!(probe.in_agent("mkdir /work").await?, "ok");

    let scripts = ["first", "second"].map(|name| {
        format!(
            "read /tmp/file-probe/hidden; read /etc/file-probe/hidden; read /mnt/file-probe/hidden; \
             list /tmp/file-probe; write /tmp/file-probe/file {name}; write /work/{name} {name}; \
             hold {name}; read /tmp/file-probe/file; list /tmp/file-probe"
        )
    });
    let scripts = scripts.each_ref().map(String::as_str);
    let key = IdempotencyKey::fresh();
    probe.start_tools(&key, &scripts).await?;
    let held = probe.reach(&["first", "second"]).await?;

    let worker = &probe.worker;
    let shown = probe
        .executor()
        .get_file_system_node(worker, "/tmp/file-probe")
        .await?
        .into_iter()
        .map(|node| node.name)
        .collect::<Vec<_>>();
    assert_eq!(shown, ["hidden"], "an inspection shows the agent's files");

    for name in ["second", "first"] {
        probe.release(held[name]).await?;
    }
    let absent = "error:NotFound;error:NotFound;error:NotFound;;ok;ok;ok";
    assert_eq!(
        probe.tools(&key, &scripts).await?,
        [
            format!("{absent};first;file"),
            format!("{absent};second;file")
        ]
    );

    assert_eq!(probe.in_tool("list /tmp/file-probe").await?, "");
    assert_eq!(
        probe
            .in_agent(
                "list /tmp/file-probe; list /etc/file-probe; list /mnt/file-probe; \
                 read /tmp/file-probe/hidden; read /work/first; read /work/second"
            )
            .await?,
        "hidden;hidden;hidden;agent;first;second"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn the_environment_of_a_tool_names_its_private_directories(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let probe = FileProbe::start(
        deps,
        last_unique_id,
        provider,
        caller,
        ToolFilesystemAccess::Allowed,
    )
    .await?;
    let script = "env TMPDIR; env TOOL_TMP; env TOOL_CONFIG";
    assert_eq!(probe.in_agent(script).await?, "/of-the-agent;unset;unset");
    assert_eq!(
        probe.in_tool(script).await?,
        "/tmp/file-probe/;/tmp/file-probe/;/etc/file-probe/"
    );
    Ok(())
}

#[derive(IntoSchema)]
struct ScriptInput {
    script: String,
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_standalone_tool_has_private_directories(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let probe = FileProbe::start(
        deps,
        last_unique_id,
        provider,
        caller,
        ToolFilesystemAccess::Allowed,
    )
    .await?;
    let deployment = probe.fixture.provider_deployment_bound_to(PROBE_AGENT_TYPE);
    let tool = ToolName::try_from("file-probe").unwrap();
    let script = "env TMPDIR; env TOOL_TMP; env TOOL_CONFIG; write /tmp/file-probe/file x; \
                  read /tmp/file-probe/file; list /tmp; list /etc/file-probe";
    let call = probe
        .executor()
        .standalone_tool(
            &probe.fixture.caller,
            deployment.registered_tools[&tool].type_id,
            "file-probe",
            "run",
            &IdempotencyKey::fresh(),
            ScriptInput {
                script: script.to_string(),
            }
            .into_typed_schema_value()?,
        )
        .await?;
    let output = call.result(probe.executor()).await?;
    let Some(invocation_session_result::Result::ToolResult(result)) = output.result else {
        anyhow::bail!("expected a tool result: {output:?}");
    };
    let result: PublicExternalToolResult = result.try_into().map_err(anyhow::Error::msg)?;
    let PublicExternalToolResult::Success(result) = result else {
        anyhow::bail!("the tool failed: {result:?}");
    };
    assert_eq!(
        result.result.unwrap().value(),
        &SchemaValue::String(
            "/tmp/file-probe/;/tmp/file-probe/;/etc/file-probe/;ok;x;file-probe;".to_string()
        )
    );
    let oplog = probe
        .executor()
        .get_oplog(&call.owned, OplogIndex::INITIAL)
        .await?;
    assert_eq!(removals_of_calls(&oplog).concat().len(), 1);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn refused_file_operations_of_a_tool_leave_the_agent_usable(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let probe = FileProbe::start(
        deps,
        last_unique_id,
        provider,
        caller,
        ToolFilesystemAccess::Allowed,
    )
    .await?;
    assert_eq!(probe.in_agent("write /secret agent").await?, "ok");
    assert_eq!(
        probe
            .in_tool(
                "write /etc/file-probe/file x; mkdir /mnt/file-probe/below; \
                 write /tmp/file-probe/file x; rename /tmp/file-probe/file /moved; \
                 rename /tmp/file-probe /moved; symlink ../../secret /tmp/file-probe/link; \
                 read /tmp/file-probe/link; read /secret; read /tmp/file-probe/file; \
                 read /secret/below; write /tmp/file-probe x"
            )
            .await?,
        "error:ReadOnlyFilesystem;error:ReadOnlyFilesystem;ok;error:CrossesDevices;\
         error:ResourceBusy;ok;error:PermissionDenied;agent;x;\
         error:NotADirectory;error:IsADirectory"
    );
    assert_eq!(
        probe.in_agent("write /after agent; list /").await?,
        "ok;after,secret"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_tool_without_access_to_the_files_of_the_agent_has_its_private_directories(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let probe = FileProbe::start(
        deps,
        last_unique_id,
        provider,
        caller,
        ToolFilesystemAccess::Denied,
    )
    .await?;
    assert_eq!(probe.in_agent("write /secret agent").await?, "ok");
    assert_eq!(
        probe
            .in_tool(
                "list /; read /secret; write /new x; write /tmp/new x; list /tmp; \
                 write /tmp/file-probe/file own; read /tmp/file-probe/file"
            )
            .await?,
        "etc,mnt,tmp;error:NotFound;error:ReadOnlyFilesystem;error:ReadOnlyFilesystem;file-probe;\
         ok;own"
    );
    assert_eq!(
        probe
            .in_tool(
                "create-in /tmp/file-probe new; list /tmp/file-probe; create-in /tmp new; \
                 create-in /etc/file-probe new; create-in /mnt/file-probe new"
            )
            .await?,
        "ok;new;error:ErrorCode::ReadOnly;error:ErrorCode::ReadOnly;error:ErrorCode::ReadOnly"
    );
    assert_eq!(probe.in_agent("list /").await?, "secret");
    Ok(())
}

/// The nested call has the same tool name, so only the invocation tells the directories apart.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_nested_call_of_the_same_tool_has_its_own_scratch(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut probe = FileProbe::start(
        deps,
        last_unique_id,
        provider,
        caller,
        ToolFilesystemAccess::Allowed,
    )
    .await?;
    let script = "write /tmp/file-probe/outer x; \
                  nest list /tmp/file-probe|write /tmp/file-probe/inner x|list /tmp/file-probe; \
                  list /tmp/file-probe";
    assert_eq!(probe.in_tool(script).await?, "ok;[;ok;inner];outer");

    let live = removals_of_calls(&probe.oplog().await?);
    assert_eq!(live.iter().map(Vec::len).collect::<Vec<_>>(), [1, 1]);
    probe.restart().await?;
    assert_eq!(probe.in_agent("list /").await?, "");
    assert_eq!(removals_of_calls(&probe.oplog().await?), live);
    Ok(())
}

/// The executor stops while two tools run. Both bodies run again, and get back the scratch files
/// that they had.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_restart_gives_running_tools_their_scratch_files_back(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut probe = FileProbe::start(
        deps,
        last_unique_id,
        provider,
        caller,
        ToolFilesystemAccess::Allowed,
    )
    .await?;
    let scripts = ["first", "second"].map(|name| {
        format!("write /tmp/file-probe/file {name}; hold {name}; read /tmp/file-probe/file")
    });
    let scripts = scripts.each_ref().map(String::as_str);
    let key = IdempotencyKey::fresh();
    probe.start_tools(&key, &scripts).await?;
    let held = probe.reach(&["first", "second"]).await?;

    probe.restart().await?;
    for name in ["second", "first"] {
        probe.release(held[name]).await?;
    }
    assert_eq!(
        probe.tools(&key, &scripts).await?,
        ["ok;ok;first", "ok;ok;second"]
    );
    assert_eq!(probe.in_tool("list /tmp/file-probe").await?, "");
    let live = removals_of_calls(&probe.oplog().await?);
    assert_eq!(live.iter().map(Vec::len).collect::<Vec<_>>(), [1, 1, 1]);

    probe.restart().await?;
    assert_eq!(probe.in_agent("list /").await?, "");
    let oplog = probe.oplog().await?;
    assert_no_error_entries(&oplog, "the second restart");
    assert_eq!(removals_of_calls(&oplog), live);
    Ok(())
}

/// Starts a tool that uses scratch, and stops the executor after the terminal of the tool is
/// stored and before the removal runs. `removal_recorded` tells whether the place of the removal
/// is stored too. Gives the probe on the restarted executor, and the start of the tool.
async fn crash_before_the_removal_runs(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    removal_recorded: bool,
) -> anyhow::Result<(FileProbe, OplogIndex)> {
    let mut probe = FileProbe::start(
        deps,
        last_unique_id,
        provider,
        caller,
        ToolFilesystemAccess::Allowed,
    )
    .await?;
    let scripts = ["write /tmp/file-probe/file x; hold body"];
    let key = IdempotencyKey::fresh();
    probe.start_tools(&key, &scripts).await?;
    let held = probe.reach(&["body"]).await?;
    let mut removal = probe
        .executor()
        .gate_next_filesystem_ordering_point_append(&probe.worker.agent_id, removal_recorded)
        .await;
    probe.release(held["body"]).await?;
    within(SETTLE_TIMEOUT, "the removal to start", removal.entered()).await?;

    let oplog = probe.oplog().await?;
    let start = oplog.starts_of(ENTITY_INVOKE_FN)[0].oplog_index;
    assert_eq!(
        oplog.call(start).terminal_count(),
        1,
        "the terminal of the tool is stored before the crash"
    );
    assert_eq!(
        removals(&oplog, start).len(),
        usize::from(removal_recorded),
        "the removal at the crash"
    );
    probe.fixture.executor = probe
        .fixture
        .executor
        .clone()
        .crash_at_gate(removal)
        .await?;
    assert_eq!(probe.tools(&key, &scripts).await?, ["ok;ok"]);
    Ok((probe, start))
}

/// The recovery removed the directories of the tool at `start` once, and a second recovery
/// replays that removal.
async fn assert_removed_once(mut probe: FileProbe, start: OplogIndex) -> anyhow::Result<()> {
    let recovered = removals(&probe.oplog().await?, start);
    assert_eq!(recovered.len(), 1);
    probe.restart().await?;
    assert_eq!(probe.in_agent("list /").await?, "");
    let oplog = probe.oplog().await?;
    assert_no_error_entries(&oplog, "the second recovery");
    assert_eq!(oplog.call(start).terminal_count(), 1);
    assert_eq!(removals(&oplog, start), recovered);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_crash_before_the_removal_is_recorded_removes_after_the_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let (probe, start) =
        crash_before_the_removal_runs(last_unique_id, deps, provider, caller, false).await?;
    assert_removed_once(probe, start).await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_crash_after_the_removal_is_recorded_replays_the_removal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let (probe, start) =
        crash_before_the_removal_runs(last_unique_id, deps, provider, caller, true).await?;
    assert_removed_once(probe, start).await
}

/// The interrupt stops the agent while the removal waits for its place in the history. The agent
/// then replays the ended tool, and removes the directories.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn an_interrupt_before_the_removal_is_recorded_removes_after_the_resume(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut probe = FileProbe::start(
        deps,
        last_unique_id,
        provider,
        caller,
        ToolFilesystemAccess::Allowed,
    )
    .await?;
    let scripts = ["write /tmp/file-probe/file x; hold body"];
    let key = IdempotencyKey::fresh();
    probe.start_tools(&key, &scripts).await?;
    let held = probe.reach(&["body"]).await?;
    let mut removal = probe
        .executor()
        .gate_next_filesystem_ordering_point_append(&probe.worker.agent_id, false)
        .await;
    probe.release(held["body"]).await?;
    within(SETTLE_TIMEOUT, "the removal to start", removal.entered()).await?;
    let oplog = probe.oplog().await?;
    let start = oplog.starts_of(ENTITY_INVOKE_FN)[0].oplog_index;
    assert_eq!(oplog.call(start).terminal_count(), 1);
    assert!(removals(&oplog, start).is_empty());

    within(
        SETTLE_TIMEOUT,
        "the interrupt",
        probe.executor().interrupt(&probe.worker),
    )
    .await??;
    removal.release();
    probe.executor().resume(&probe.worker, false).await?;
    assert_eq!(probe.tools(&key, &scripts).await?, ["ok;ok"]);
    assert_removed_once(probe, start).await
}

/// The method can return while its tool still runs. A snapshot before the end of the tool would
/// lose its scratch files, because it holds only the files of the agent.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_snapshot_waits_for_the_removal_after_a_detached_tool(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    with_snapshot_store(|store| async move {
        let overrides = TestExecutorOverrides {
            filesystem_snapshot_store: Some((store, FilesystemSnapshotUploadConfig::default())),
            ..TestExecutorOverrides::configured(|config| {
                config.oplog.default_snapshotting = SnapshotPolicy::EveryNInvocation { count: 1 };
            })
        };
        let mut probe = FileProbe::start_with(
            deps,
            last_unique_id,
            provider,
            caller,
            ToolFilesystemAccess::Allowed,
            overrides,
        )
        .await?;
        let key = IdempotencyKey::fresh();
        let script = "write /tmp/file-probe/file x; hold body; write /work agent";
        probe
            .executor()
            .invoke_agent_with_key(
                &probe.fixture.caller,
                &probe.agent,
                &key,
                "detach_tool",
                data_value!(script),
            )
            .await?;
        let held = probe.reach(&["body"]).await?;
        probe.release(held["body"]).await?;
        within(
            SETTLE_TIMEOUT,
            "the caller of the detached tool",
            probe.executor().invoke_and_await_agent_with_key(
                &probe.fixture.caller,
                &probe.agent,
                &key,
                "detach_tool",
                data_value!(script),
            ),
        )
        .await??;
        crate::filesystem_snapshots::newest_snapshot_confirmed(probe.executor(), &probe.worker)
            .await?;

        let oplog = probe.oplog().await?;
        let start = oplog.starts_of(ENTITY_INVOKE_FN)[0].oplog_index;
        let removed = removals(&oplog, start);
        assert_eq!(removed.len(), 1);
        let snapshot = oplog
            .iter()
            .find(|entry| {
                entry.oplog_index > start && matches!(entry.entry, PublicOplogEntry::Snapshot(_))
            })
            .expect("a snapshot follows the invocation");
        assert!(
            snapshot.oplog_index > removed[0],
            "the snapshot at {} is before the removal at {}",
            snapshot.oplog_index,
            removed[0]
        );

        probe.restart().await?;
        assert_eq!(probe.in_agent("list /; read /work").await?, "work;agent");
        assert_eq!(probe.in_tool("list /tmp/file-probe").await?, "");
        assert_no_error_entries(&probe.oplog().await?, "the restart from the snapshot");
        Ok(())
    })
    .await
}

/// Finds the private directories that have the file `/tmp/file-probe/file` of a running tool.
fn private_directories_on_disk(directory: &Path) -> anyhow::Result<Option<PathBuf>> {
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let path = entry.path();
        if directory.ends_with("invocations") {
            if path.join("tmp/file").exists() {
                return Ok(Some(path));
            }
        } else if let Some(found) = private_directories_on_disk(&path)? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// Makes the removal of the private directories of the running tool fail, and gives the path of
/// the directories. The scratch file stays on disk.
fn make_removal_fail(root: &Path) -> anyhow::Result<PathBuf> {
    let private = private_directories_on_disk(root)?
        .ok_or_else(|| anyhow::anyhow!("the scratch file is not on disk"))?;
    // The removal of a directory fails on the file in its place.
    std::fs::rename(&private, private.with_extension("kept"))?;
    std::fs::write(&private, "")?;
    Ok(private)
}

/// Keeps the filesystems of the executor in `root`, where a test can reach them.
fn filesystems_in(root: &Path) -> TestExecutorOverrides {
    let root: Box<Path> = root.into();
    TestExecutorOverrides::configured(move |config| {
        without_snapshots(config);
        config.filesystem_storage.mode = FilesystemStorageMode::Directory { root: root.clone() };
    })
}

/// The removal fails after the terminal of the tool is stored, and the scratch file stays on disk.
/// The next write of the agent then runs on a new filesystem, where a replay did the removal.
/// `root` holds the filesystems of the executor.
async fn assert_failed_removal_recovers(mut probe: FileProbe, root: &Path) -> anyhow::Result<()> {
    let scripts = ["fill /tmp/file-probe/file 6291456; hold body"];
    let key = IdempotencyKey::fresh();
    probe.start_tools(&key, &scripts).await?;
    let held = probe.reach(&["body"]).await?;
    let private = make_removal_fail(root)?;
    probe.release(held["body"]).await?;
    assert_eq!(probe.tools(&key, &scripts).await?, ["ok;ok"]);

    assert_eq!(probe.in_agent("fill /after 6291456").await?, "ok");
    assert!(
        !private.exists(),
        "the write ran on the filesystem of the failed removal"
    );
    let oplog = probe.oplog().await?;
    let start = oplog.starts_of(ENTITY_INVOKE_FN)[0].oplog_index;
    assert_eq!(oplog.call(start).terminal_count(), 1);
    let removed = removals(&oplog, start);
    assert_eq!(removed.len(), 1);

    probe.executor().simulated_crash(&probe.worker).await?;
    assert_eq!(probe.in_agent("list /").await?, "after");
    assert_eq!(probe.tools(&key, &scripts).await?, ["ok;ok"]);
    assert_eq!(removals(&probe.oplog().await?, start), removed);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn the_agent_continues_on_a_new_filesystem_after_a_failed_removal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let overrides = filesystems_in(root.path());
    let probe = FileProbe::start_with(
        deps,
        last_unique_id,
        provider,
        caller,
        ToolFilesystemAccess::Allowed,
        overrides,
    )
    .await?;
    assert_failed_removal_recovers(probe, root.path()).await
}

/// Runs two tools, which hold at `first` and `second`. The removal of the first one fails while the
/// second one holds, and the second one then goes on. Gives the outcomes of both.
async fn fail_removal_beside_a_running_tool(
    probe: &mut FileProbe,
    root: &Path,
    scripts: [&str; 2],
) -> anyhow::Result<Vec<String>> {
    let key = IdempotencyKey::fresh();
    probe.start_tools(&key, &scripts).await?;
    let held = probe.reach(&["first", "second"]).await?;
    let private = make_removal_fail(root)?;
    let mut removal = probe
        .executor()
        .gate_next_filesystem_ordering_point_append(&probe.worker.agent_id, true)
        .await;
    probe.release(held["first"]).await?;
    within(SETTLE_TIMEOUT, "the removal to start", removal.entered()).await?;
    // The removal holds the order of the file effects until it fails, so each effect of the second
    // tool comes after the failure.
    removal.release();
    probe.release(held["second"]).await?;
    let outcomes = probe.tools(&key, &scripts).await?;

    assert_eq!(probe.in_agent("stat /").await?, "directory");
    assert!(!private.exists());
    let oplog = probe.oplog().await?;
    for start in oplog.starts_of(ENTITY_INVOKE_FN) {
        assert_eq!(oplog.call(start.oplog_index).terminal_count(), 1);
        assert_eq!(removals(&oplog, start.oplog_index).len(), 1);
    }
    Ok(outcomes)
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_running_tool_continues_on_a_new_filesystem_after_a_failed_removal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let mut probe = FileProbe::start_with(
        deps,
        last_unique_id,
        provider,
        caller,
        ToolFilesystemAccess::Allowed,
        filesystems_in(root.path()),
    )
    .await?;
    let scripts = [
        "write /tmp/file-probe/file x; hold first",
        "hold second; write /work second",
    ];
    assert_eq!(
        fail_removal_beside_a_running_tool(&mut probe, root.path(), scripts).await?,
        ["ok;ok", "ok;ok"]
    );
    assert_eq!(probe.in_agent("read /work").await?, "second");
    Ok(())
}

/// The second tool has only its own removal left, which the invalid filesystem refuses. The agent
/// recovers, but this is not a failure of the invocation, so the retry policy does not count it.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_removal_after_a_failed_removal_uses_no_retry_of_the_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let mut probe = FileProbe::start_with(
        deps,
        last_unique_id,
        provider,
        caller,
        ToolFilesystemAccess::Allowed,
        filesystems_in(root.path()),
    )
    .await?;
    let scripts = [
        "write /tmp/file-probe/file x; hold first",
        "write /tmp/file-probe/other x; hold second",
    ];
    assert_eq!(
        fail_removal_beside_a_running_tool(&mut probe, root.path(), scripts).await?,
        ["ok;ok", "ok;ok"]
    );
    assert_eq!(counted_errors(&probe.oplog().await?), 0);
    Ok(())
}

/// Runs `before` in the agent, then a tool whose removal fails, and then `after` in the agent, all in
/// one invocation. Gives the outcomes of the agent's own steps.
///
/// The invalid filesystem refuses the first file call of `after`. The refusal must not become the
/// result of the call, and it is not a failure of the invocation.
async fn use_files_around_a_failed_removal(
    probe: &mut FileProbe,
    root: &Path,
    before: &str,
    after: &str,
) -> anyhow::Result<String> {
    let script = format!("{before}; nest write /tmp/file-probe/file x|hold body; {after}");
    let key = IdempotencyKey::fresh();
    probe.start_in_agent(&key, &script).await?;
    let held = probe.reach(&["body"]).await?;
    let private = make_removal_fail(root)?;
    probe.release(held["body"]).await?;
    let outcomes = probe.result_in_agent(&key, &script).await?;

    assert!(!private.exists(), "{after} ran on the invalid filesystem");
    let oplog = probe.oplog().await?;
    assert_eq!(counted_errors(&oplog), 0, "{after} used a retry");
    let recoveries = oplog.count_of(|entry| {
        matches!(entry, PublicOplogEntry::Error(error) if error.kind == OplogErrorKind::Recovery)
    });
    assert_eq!(recoveries, 1, "{after} was not refused");
    Ok(outcomes.replace("[ok;ok];", ""))
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn an_invocation_uses_a_file_after_a_failed_removal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (step, outcome, content) in [
        ("stat /work", "file", "content"),
        ("stat-open", "7", "content"),
        ("resize-open 3", "ok", "con"),
        ("p3-stat /work", "file", "content"),
        ("p3-stat-open", "7", "content"),
        ("p3-resize-open 3", "ok", "con"),
        ("p3-same-open", "true", "content"),
        ("p3-write-open new", "ok", "newtent"),
    ] {
        let root = tempfile::tempdir()?;
        let mut probe = FileProbe::start_with(
            deps,
            last_unique_id,
            provider,
            caller,
            ToolFilesystemAccess::Allowed,
            filesystems_in(root.path()),
        )
        .await?;
        assert_eq!(probe.in_agent("write /work content").await?, "ok");
        let outcomes =
            use_files_around_a_failed_removal(&mut probe, root.path(), "open /work", step).await?;
        assert_eq!(outcomes, format!("ok;{outcome}"), "{step}");

        probe.executor().simulated_crash(&probe.worker).await?;
        assert_eq!(
            probe.in_agent("read /work").await?,
            content,
            "the replay of {step}"
        );
    }
    Ok(())
}

/// The stream has read only its first chunk when the filesystem becomes invalid. The refusal of the
/// next chunk must not look like the end of the file.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn an_open_read_stream_gives_the_whole_file_after_a_failed_removal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let mut probe = FileProbe::start_with(
        deps,
        last_unique_id,
        provider,
        caller,
        ToolFilesystemAccess::Allowed,
        filesystems_in(root.path()),
    )
    .await?;
    assert_eq!(probe.in_agent("fill /large 200000").await?, "ok");
    let outcomes = use_files_around_a_failed_removal(
        &mut probe,
        root.path(),
        "p3-read /large",
        "p3-read-rest",
    )
    .await?;
    assert_eq!(outcomes, "ok;200000");
    Ok(())
}

/// The update waits for the end of the tool. A periodic snapshot is due before it, so the agent goes
/// from one to the other without becoming idle. The update must not take its snapshot on the
/// filesystem of the failed removal, because a failed update is final.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_manual_update_after_a_failed_removal_runs_on_a_new_filesystem(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let storage: Box<Path> = root.path().into();
    let overrides = TestExecutorOverrides::configured(move |config| {
        config.oplog.default_snapshotting = SnapshotPolicy::EveryNInvocation { count: 1 };
        config.filesystem_storage.mode = FilesystemStorageMode::Directory {
            root: storage.clone(),
        };
    });
    let mut probe = FileProbe::start_with(
        deps,
        last_unique_id,
        provider,
        caller,
        ToolFilesystemAccess::Allowed,
        overrides,
    )
    .await?;
    let scripts = ["write /tmp/file-probe/file x; hold body"];
    let key = IdempotencyKey::fresh();
    probe.start_tools(&key, &scripts).await?;
    let held = probe.reach(&["body"]).await?;
    let private = make_removal_fail(root.path())?;
    let updated = probe
        .executor()
        .update_component(&probe.fixture.caller.id, &caller.wasm_name)
        .await?;
    probe.fixture.environment_state.set_tool_deployment(
        probe.fixture.context.default_environment_id,
        probe.fixture.caller.id,
        updated.revision,
        Some(probe_deployment(
            &probe.fixture,
            ToolFilesystemAccess::Allowed,
        )),
    );
    probe
        .executor()
        .manual_update_worker(&probe.worker, updated.revision, false)
        .await?;
    probe.release(held["body"]).await?;
    assert_eq!(probe.tools(&key, &scripts).await?, ["ok;ok"]);

    // The agent runs this after the update.
    assert_eq!(probe.in_agent("list /").await?, "");
    assert!(!private.exists());
    let metadata = probe.executor().get_worker_metadata(&probe.worker).await?;
    assert_eq!(metadata.component_revision, updated.revision);
    Ok(())
}

#[cfg(target_os = "linux")]
const QUOTA_BYTES: u64 = 10 * 1024 * 1024;

/// The scratch file that stays on disk and the file of the agent do not both fit in
/// [`QUOTA_BYTES`]. A replay has the space of the scratch file, so the write must have it too.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires the privileged managed XFS test runner"]
#[tracing::instrument]
#[timeout("4m")]
async fn managed_xfs_quota_does_not_count_scratch_after_a_failed_removal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let root = PathBuf::from(
        std::env::var_os("GOLEM_MANAGED_XFS_TEST_ROOT")
            .expect("GOLEM_MANAGED_XFS_TEST_ROOT must name the mounted XFS test root"),
    );
    let overrides = golem_worker_executor_test_utils::agent_storage_quota_on_managed_xfs(
        QUOTA_BYTES,
        root.clone(),
    )?;
    let probe = FileProbe::start_with(
        deps,
        last_unique_id,
        provider,
        caller,
        ToolFilesystemAccess::Allowed,
        overrides,
    )
    .await?;
    assert_failed_removal_recovers(probe, &root).await
}

/// Each `fill` needs more than half of [`QUOTA_BYTES`]. One tool can use the space of a tool that
/// ended, but not of one that runs, and a replay repeats both outcomes. The guest's standard
/// library reports each failed stream write as `InputOutputError`.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires the privileged managed XFS test runner"]
#[tracing::instrument]
#[timeout("4m")]
async fn managed_xfs_scratch_of_overlapping_tools_shares_the_quota_of_the_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let root = std::env::var_os("GOLEM_MANAGED_XFS_TEST_ROOT")
        .expect("GOLEM_MANAGED_XFS_TEST_ROOT must name the mounted XFS test root");
    let overrides = golem_worker_executor_test_utils::agent_storage_quota_on_managed_xfs(
        QUOTA_BYTES,
        root.into(),
    )?;
    let mut probe = FileProbe::start_with(
        deps,
        last_unique_id,
        provider,
        caller,
        ToolFilesystemAccess::Allowed,
        overrides,
    )
    .await?;
    let fill = "fill /tmp/file-probe/file 6291456";
    for _ in 0..3 {
        assert_eq!(probe.in_tool(fill).await?, "ok");
    }

    let first = format!("{fill}; hold filled");
    let second = format!(
        "hold start; {fill}; remove /tmp/file-probe/file; write /tmp/file-probe/small x; \
         hold refused"
    );
    let scripts = [first.as_str(), second.as_str()];
    let key = IdempotencyKey::fresh();
    probe.start_tools(&key, &scripts).await?;
    let held = probe.reach(&["filled", "start"]).await?;
    probe.release(held["start"]).await?;
    let refused = probe.reach(&["refused"]).await?;
    probe.release(refused["refused"]).await?;
    probe.release(held["filled"]).await?;
    assert_eq!(
        probe.tools(&key, &scripts).await?,
        ["ok;ok", "ok;error:InputOutputError;ok;ok;ok"]
    );
    assert_eq!(probe.in_tool(fill).await?, "ok");
    assert_eq!(probe.in_agent("write /after agent").await?, "ok");

    let live = removals_of_calls(&probe.oplog().await?);
    assert_eq!(live.iter().map(Vec::len).collect::<Vec<_>>(), [1; 6]);
    probe.executor().simulated_crash(&probe.worker).await?;
    assert_eq!(probe.in_agent("list /").await?, "after");
    let oplog = probe.oplog().await?;
    assert_no_error_entries(&oplog, "the reconstruction");
    assert_eq!(removals_of_calls(&oplog), live);
    Ok(())
}

/// Two restarts replay the removals that `probe` recorded, and add none.
async fn assert_removals_replay(
    probe: &mut FileProbe,
    removals_per_call: &[usize],
) -> anyhow::Result<()> {
    let live = removals_of_calls(&probe.oplog().await?);
    assert_eq!(
        live.iter().map(Vec::len).collect::<Vec<_>>(),
        removals_per_call
    );
    for restart in ["the first restart", "the second restart"] {
        probe.restart().await?;
        assert_eq!(probe.in_agent("list /").await?, "", "{restart}");
        let oplog = probe.oplog().await?;
        assert_no_error_entries(&oplog, restart);
        assert_eq!(removals_of_calls(&oplog), live, "{restart}");
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_removal_is_recorded_only_after_a_file_effect_of_the_tool(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut probe = FileProbe::start(
        deps,
        last_unique_id,
        provider,
        caller,
        ToolFilesystemAccess::Allowed,
    )
    .await?;
    assert_eq!(probe.in_tool("env TOOL_TMP").await?, "/tmp/file-probe/");
    assert_eq!(probe.in_tool("stat /tmp/file-probe").await?, "directory");
    assert_eq!(probe.in_tool("write /tmp/file-probe/file x").await?, "ok");
    assert_removals_replay(&mut probe, &[0, 0, 1]).await
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn the_removal_after_a_trap_replays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut probe = FileProbe::start(
        deps,
        last_unique_id,
        provider,
        caller,
        ToolFilesystemAccess::Allowed,
    )
    .await?;
    assert_eq!(
        probe.in_tool("write /tmp/file-probe/file x; trap").await?,
        "failed"
    );
    assert_eq!(probe.in_tool("list /tmp/file-probe").await?, "");
    assert_removals_replay(&mut probe, &[1, 1]).await
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn the_removal_after_a_cancellation_replays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut probe = FileProbe::start(
        deps,
        last_unique_id,
        provider,
        caller,
        ToolFilesystemAccess::Allowed,
    )
    .await?;
    cancel_running_tool(&mut probe, false).await?;
    assert_eq!(probe.in_tool("list /tmp/file-probe").await?, "");
    assert_removals_replay(&mut probe, &[1, 1]).await
}

/// The body runs its steps again after a restart, and its caller cancels it then.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn the_removal_after_a_cancellation_of_a_restarted_tool_replays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut probe = FileProbe::start(
        deps,
        last_unique_id,
        provider,
        caller,
        ToolFilesystemAccess::Allowed,
    )
    .await?;
    cancel_running_tool(&mut probe, true).await?;
    assert_eq!(probe.in_tool("list /tmp/file-probe").await?, "");
    assert_removals_replay(&mut probe, &[1, 1]).await
}

/// Cancels a tool that uses scratch while it holds. `restart` stops the executor first.
async fn cancel_running_tool(probe: &mut FileProbe, restart: bool) -> anyhow::Result<()> {
    let key = IdempotencyKey::fresh();
    let call = data_value!("write /tmp/file-probe/file x; hold body");
    probe
        .executor()
        .invoke_agent_with_key(
            &probe.fixture.caller,
            &probe.agent,
            &key,
            "cancel_tool",
            call.clone(),
        )
        .await?;
    let held = probe.reach(&["cancel", "body"]).await?;
    if restart {
        probe.restart().await?;
    }
    probe.release(held["cancel"]).await?;
    let outcome: String = within(
        RESTART_CALL_TIMEOUT,
        "the cancelled call",
        probe.executor().invoke_and_await_agent_with_key(
            &probe.fixture.caller,
            &probe.agent,
            &key,
            "cancel_tool",
            call,
        ),
    )
    .await??
    .into_typed()?;
    assert_eq!(outcome, "cancelled");
    Ok(())
}
