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

use super::support::{
    CALLER_AGENT_TYPE, ENTITY_INVOKE_FN, ToolCallerFixture, agent_type_owner,
    audit_middleware_parameters, extracted_metadata, filesystem_cursor_none,
    filesystem_optional_line, filesystem_tool_input, install_middleware_chain,
    invoke_filesystem_tool, invoke_filesystem_tool_success,
};
use super::*;
use crate::agent::invoke_and_await_agent_by_id;
use crate::fork::start_with_local_resume_and;
use golem_common::model::AgentId;
use golem_common::model::agent::extraction::ExtractedComponentMetadata;
use golem_common::model::component::ComponentDto;
use golem_common::schema::tool::Tool;
use golem_test_framework::dsl::poll_until;
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use golem_worker_executor::worker::EvictionClass;
use std::sync::Mutex;
use test_r::test;

const PATH_POLICY_NAME: &str = "path-policy";

/// How long the test waits between two checks while a path-policy owner unloads.
const UNLOAD_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// The audit sink of the audit middleware: it keeps every committed audit record. Dropping it
/// stops the server.
struct PathPolicyAuditSink {
    url: String,
    committed: Arc<Mutex<Vec<serde_json::Value>>>,
    _server: LocalHttpServer,
}

impl PathPolicyAuditSink {
    async fn start() -> anyhow::Result<Self> {
        async fn commit(
            State(committed): State<Arc<Mutex<Vec<serde_json::Value>>>>,
            axum::Json(record): axum::Json<serde_json::Value>,
        ) -> axum::http::StatusCode {
            committed.lock().unwrap().push(record);
            axum::http::StatusCode::NO_CONTENT
        }

        let committed = Arc::new(Mutex::new(Vec::new()));
        let server = LocalHttpServer::serve(
            Router::new()
                .route("/records", post(commit))
                .with_state(committed.clone()),
        )
        .await?;
        Ok(Self {
            url: server.url("/records"),
            committed,
            _server: server,
        })
    }

    fn committed_count(&self) -> usize {
        self.committed.lock().unwrap().len()
    }
}

/// The metadata of the filesystem tools, which export the path-policy middleware, and of the
/// audit middleware, and the audit sink.
struct PathPolicySetup {
    filesystem_metadata: ExtractedComponentMetadata,
    audit_metadata: ExtractedComponentMetadata,
    audit_sink: PathPolicyAuditSink,
}

/// The stored filesystem tools and audit middleware components.
struct PathPolicyComponents {
    filesystem: ComponentDto,
    audit: ComponentDto,
}

impl PathPolicySetup {
    /// Extracts the metadata, failing when the filesystem tools do not export the path-policy
    /// middleware, then starts the audit sink.
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        filesystem_tools: &PrecompiledComponent,
        audit: &PrecompiledComponent,
    ) -> anyhow::Result<Self> {
        let filesystem_metadata = extracted_metadata(deps, &filesystem_tools.wasm_name).await?;
        if !filesystem_metadata
            .tool_middlewares
            .iter()
            .any(|definition| definition.name == PATH_POLICY_NAME)
        {
            anyhow::bail!(
                "GOL-605 dependency missing: component '{}' does not export universal middleware '{}@0.1.0'",
                filesystem_tools.wasm_name,
                PATH_POLICY_NAME
            );
        }
        let audit_metadata = extracted_metadata(deps, &audit.wasm_name).await?;
        let audit_sink = PathPolicyAuditSink::start().await?;
        Ok(Self {
            filesystem_metadata,
            audit_metadata,
            audit_sink,
        })
    }

    /// The filesystem tools, bound to [`CALLER_AGENT_TYPE`].
    fn deployment(
        &self,
        account_id: AccountId,
        components: &PathPolicyComponents,
    ) -> ToolDeploymentState {
        ToolDeployment::new(account_id, &components.filesystem)
            .tools(self.filesystem_metadata.tools.clone())
            .bound_to(CALLER_AGENT_TYPE)
            .build()
    }

    /// Installs on `deployment` the chain `audit -> path-policy` of `tool_name` for
    /// [`CALLER_AGENT_TYPE`], with filesystem access for the path policy and the tool.
    fn install_chain(
        &self,
        deployment: &mut ToolDeploymentState,
        components: &PathPolicyComponents,
        tool_name: &str,
        base: &str,
        allowed_root: &str,
    ) {
        let agent_type = AgentTypeName(CALLER_AGENT_TYPE.to_string());
        let tool_name = ToolName::try_from(tool_name).unwrap();
        let audit_definitions = &self.audit_metadata.tool_middlewares;
        let filesystem_middlewares = &self.filesystem_metadata.tool_middlewares;
        let audit = audit_definitions
            .iter()
            .find(|definition| definition.name == "audit")
            .expect("shipped audit middleware metadata");
        let path_policy = filesystem_middlewares
            .iter()
            .find(|definition| definition.name == PATH_POLICY_NAME)
            .expect("GOL-605 path-policy middleware metadata");

        install_middleware_chain(
            deployment,
            &agent_type,
            &tool_name,
            &components.audit,
            audit_definitions,
            vec![(
                audit.name.as_str(),
                audit_middleware_parameters(audit, "path-policy-acceptance", &self.audit_sink.url),
            )],
        );
        let owner = agent_type_owner(CALLER_AGENT_TYPE);
        let audit_occurrence = deployment
            .tool_middleware_chains
            .get_mut(&owner)
            .unwrap()
            .remove(&tool_name)
            .unwrap()
            .occurrences
            .into_iter()
            .next()
            .unwrap();

        install_middleware_chain(
            deployment,
            &agent_type,
            &tool_name,
            &components.filesystem,
            filesystem_middlewares,
            vec![(
                path_policy.name.as_str(),
                path_policy_parameters(path_policy, base, allowed_root),
            )],
        );
        let chain = deployment
            .tool_middleware_chains
            .get_mut(&owner)
            .unwrap()
            .get_mut(&tool_name)
            .unwrap();
        chain.occurrences[0].filesystem_access = ToolFilesystemAccess::Allowed;
        chain.occurrences.insert(0, audit_occurrence);
        deployment
            .tool_bindings
            .get_mut(&owner)
            .unwrap()
            .get_mut(&tool_name)
            .unwrap()
            .filesystem_access = ToolFilesystemAccess::Allowed;
    }
}

fn path_policy_parameters(
    definition: &ToolMiddleware,
    base: &str,
    allowed_root: &str,
) -> TypedSchemaValue {
    TypedSchemaValue::new(
        definition.parameter_schema.clone(),
        SchemaValue::Record {
            fields: vec![
                SchemaValue::String(base.to_string()),
                SchemaValue::List {
                    elements: vec![SchemaValue::Record {
                        fields: vec![
                            SchemaValue::String(allowed_root.to_string()),
                            SchemaValue::List {
                                elements: vec![
                                    SchemaValue::Enum { case: 0 },
                                    SchemaValue::Enum { case: 1 },
                                ],
                            },
                        ],
                    }],
                },
            ],
        },
    )
}

fn write_input(path: &str, content: &str) -> TypedSchemaValue {
    filesystem_tool_input(vec![
        (
            "path",
            SchemaType::string(),
            SchemaValue::String(path.to_string()),
        ),
        (
            "content",
            SchemaType::string(),
            SchemaValue::String(content.to_string()),
        ),
        (
            "create-parent-directories",
            SchemaType::bool(),
            SchemaValue::Bool(true),
        ),
    ])
}

fn read_input(path: &str) -> TypedSchemaValue {
    filesystem_tool_input(vec![
        (
            "path",
            SchemaType::string(),
            SchemaValue::String(path.to_string()),
        ),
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
    ])
}

fn assert_path_policy_denied(
    result: Result<Option<SchemaValue>, SerializableToolRpcError>,
    expected_operation_case: u32,
    expected_supplied_path: &str,
) -> anyhow::Result<()> {
    let Err(SerializableToolRpcError::RemoteToolError(error)) = result else {
        anyhow::bail!("expected path-policy denial, got {result:?}");
    };
    let SerializableToolError::CustomError(error) = error.as_ref() else {
        anyhow::bail!("expected path-policy custom error, got {error:?}");
    };
    assert_eq!(error.name, "path-policy-denied");
    let SchemaValue::Record { fields } = error.payload.value() else {
        anyhow::bail!("path-policy-denied payload must be a record");
    };
    assert_eq!(
        fields[0],
        SchemaValue::Enum {
            case: expected_operation_case
        }
    );
    assert_eq!(fields[1], SchemaValue::String("path".to_string()));
    assert_eq!(
        fields[2],
        SchemaValue::String(expected_supplied_path.to_string())
    );
    assert!(matches!(fields[3], SchemaValue::Option { inner: Some(_) }));
    assert!(matches!(fields[4], SchemaValue::List { .. }));
    assert!(matches!(fields[5], SchemaValue::String(_)));
    Ok(())
}

fn filesystem_definitions(metadata: &ExtractedComponentMetadata) -> BTreeMap<ToolName, Tool> {
    metadata
        .tools
        .iter()
        .map(|definition| {
            let name = definition
                .name()
                .expect("filesystem tool has a root command");
            (ToolName::try_from(name).unwrap(), definition.clone())
        })
        .collect()
}

fn assert_read_content(value: SchemaValue, expected: &str) {
    let SchemaValue::Record { fields } = value else {
        panic!("read-file result must be a record");
    };
    assert_eq!(fields[0], SchemaValue::String(expected.to_string()));
}

#[test]
#[timeout("5m")]
async fn named_fork_replays_guest_tool_calls_with_path_policy(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("filesystem_tools")] filesystem_tools: &PrecompiledComponent,
    #[tagged_as("audit_middleware")] audit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    exercise_named_fork_tool_replay(
        last_unique_id,
        deps,
        caller,
        filesystem_tools,
        audit,
        false,
        false,
    )
    .await
}

#[test]
#[timeout("5m")]
async fn named_fork_replays_guest_tool_calls_with_path_policy_and_audit(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("filesystem_tools")] filesystem_tools: &PrecompiledComponent,
    #[tagged_as("audit_middleware")] audit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    exercise_named_fork_tool_replay(
        last_unique_id,
        deps,
        caller,
        filesystem_tools,
        audit,
        true,
        false,
    )
    .await
}

#[test]
#[timeout("5m")]
async fn named_fork_replays_guest_tool_calls_with_path_policy_at_incomplete_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("filesystem_tools")] filesystem_tools: &PrecompiledComponent,
    #[tagged_as("audit_middleware")] audit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    exercise_named_fork_tool_replay(
        last_unique_id,
        deps,
        caller,
        filesystem_tools,
        audit,
        false,
        true,
    )
    .await
}

/// A caller agent type whose `write-file` and `read-file` tools run through the path policy,
/// behind the audit middleware when `audited`, on an executor whose fork activation stays local.
struct NamedForkOwner {
    setup: PathPolicySetup,
    context: TestContext,
    environment_state: Arc<TestEnvironmentStateService>,
    audited: bool,
    executor: TestWorkerExecutor,
    caller_component: ComponentDto,
    /// How many audit records one tool call commits.
    audit_calls_per_tool: usize,
}

/// The overrides of every start of the named-fork executor. Without the audit middleware, every
/// payload is offloaded.
fn named_fork_overrides(
    environment_state: &Arc<TestEnvironmentStateService>,
    audited: bool,
) -> TestExecutorOverrides {
    TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        configure: Some(Arc::new(move |config| {
            config.oplog.default_snapshotting = SnapshotPolicy::Disabled;
            if !audited {
                config.oplog.max_payload_size = 1;
            }
        })),
        ..Default::default()
    }
}

impl NamedForkOwner {
    async fn start(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        caller: &PrecompiledComponent,
        filesystem_tools: &PrecompiledComponent,
        audit: &PrecompiledComponent,
        audited: bool,
    ) -> anyhow::Result<Self> {
        let setup = PathPolicySetup::start(deps, filesystem_tools, audit).await?;
        let context = TestContext::new(last_unique_id);
        let environment_state = Arc::new(TestEnvironmentStateService::default());
        let executor = start_with_local_resume_and(
            deps,
            &context,
            named_fork_overrides(&environment_state, audited),
        )
        .await?;
        let caller_component = executor
            .component_dep(&context.default_environment_id, caller)
            .store()
            .await?;
        let components = PathPolicyComponents {
            filesystem: executor
                .component_dep(&context.default_environment_id, filesystem_tools)
                .store()
                .await?,
            audit: executor
                .component_dep(&context.default_environment_id, audit)
                .store()
                .await?,
        };
        let mut deployment = setup.deployment(context.account_id, &components);
        for tool_name in ["write-file", "read-file"] {
            setup.install_chain(
                &mut deployment,
                &components,
                tool_name,
                "/workspace",
                "allowed",
            );
            if !audited {
                deployment
                    .tool_middleware_chains
                    .get_mut(&agent_type_owner(CALLER_AGENT_TYPE))
                    .unwrap()
                    .get_mut(&ToolName::try_from(tool_name).unwrap())
                    .unwrap()
                    .occurrences
                    .remove(0);
            }
        }
        environment_state.set_tool_deployment(
            context.default_environment_id,
            caller_component.id,
            caller_component.revision,
            Some(deployment),
        );
        Ok(Self {
            setup,
            context,
            environment_state,
            audited,
            executor,
            caller_component,
            audit_calls_per_tool: usize::from(audited),
        })
    }

    fn audit_records(&self) -> usize {
        self.setup.audit_sink.committed_count()
    }

    async fn read_state(&self, agent: &OwnedAgentId) -> anyhow::Result<Result<String, String>> {
        invoke_and_await_agent_by_id(
            &self.executor,
            &self.caller_component,
            agent,
            None,
            "filesystem_policy_read",
            data_value!("allowed/state.txt".to_string()),
        )
        .await?
        .into_typed()
    }
}

/// The parent and the audit records of its first call.
struct ForkParent {
    parent: OwnedAgentId,
    original_audit_records: Vec<serde_json::Value>,
}

const PARENT_CONTENT: &str = "parent checkpoint bytes";
const CHILD_CONTENT: &str = "child-only edit";

/// The parent writes and reads its state through the tool chain.
async fn the_parent_writes_through_the_chain(owner: &NamedForkOwner) -> anyhow::Result<ForkParent> {
    let executor = &owner.executor;
    let parent_name = agent_key!(CALLER_AGENT_TYPE, "fork-parent");
    let parent = executor
        .start_agent(&owner.caller_component.id, parent_name.clone())
        .await?;
    let evidence: Result<Vec<String>, String> = executor
        .invoke_and_await_agent(
            &owner.caller_component,
            &parent_name,
            "filesystem_policy_write_read",
            data_value!("allowed/state.txt".to_string(), PARENT_CONTENT.to_string()),
        )
        .await?
        .into_typed()?;
    assert_eq!(
        evidence.map_err(anyhow::Error::msg)?,
        vec!["created", "23", PARENT_CONTENT, "1", "1", "none"]
    );
    assert_eq!(owner.audit_records(), 2 * owner.audit_calls_per_tool);
    let original_audit_records = owner.setup.audit_sink.committed.lock().unwrap().clone();
    Ok(ForkParent {
        parent,
        original_audit_records,
    })
}

/// The child forked at the cut replays the copied tool calls without repeating their audit
/// effects, and its own edit does not reach the parent.
async fn the_fork_replays_the_tool_calls(
    owner: &NamedForkOwner,
    parent: &ForkParent,
    incomplete: bool,
) -> anyhow::Result<OwnedAgentId> {
    let executor = &owner.executor;
    let parent = &parent.parent;
    let history = executor.get_oplog(parent, OplogIndex::INITIAL).await?;
    let cut = if incomplete {
        history
            .starts_of(ENTITY_INVOKE_FN)
            .first()
            .expect("first entity Start")
            .oplog_index
    } else {
        history
            .last()
            .expect("completed parent history")
            .oplog_index
    };
    assert!(
        history
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Start(_)))
    );

    let child = executor.fork_worker(parent, cut).await?;
    let copied = executor.get_oplog(&child, OplogIndex::INITIAL).await?;
    for entry in history.iter().filter(|entry| entry.oplog_index <= cut) {
        if let PublicOplogEntry::Start(start) = &entry.entry {
            let copy = copied
                .iter()
                .find(|copy| copy.oplog_index == entry.oplog_index)
                .unwrap();
            let PublicOplogEntry::Start(copied_start) = &copy.entry else {
                panic!("fork changed a Start's entry kind");
            };
            assert_eq!(copied_start.function_name, start.function_name);
            assert_eq!(copied_start.parent_start_index, start.parent_start_index);
            if start.function_name == ENTITY_INVOKE_FN {
                assert_eq!(copied_start.request, start.request);
            }
        }
    }
    let restored = owner.read_state(&child).await?;
    assert_eq!(restored.map_err(anyhow::Error::msg)?, PARENT_CONTENT);
    assert_eq!(
        executor
            .get_file_contents(&child, "/workspace/allowed/state.txt")
            .await?,
        PARENT_CONTENT.as_bytes()
    );
    assert_eq!(
        owner.audit_records(),
        3 * owner.audit_calls_per_tool,
        "completed replay must not repeat audit HTTP effects"
    );

    let edited: Result<Vec<String>, String> = invoke_and_await_agent_by_id(
        executor,
        &owner.caller_component,
        &child,
        None,
        "filesystem_policy_write_read",
        data_value!("allowed/state.txt".to_string(), CHILD_CONTENT.to_string()),
    )
    .await?
    .into_typed()?;
    assert_eq!(
        edited.map_err(anyhow::Error::msg)?,
        vec!["replaced", "15", CHILD_CONTENT, "1", "1", "none"]
    );
    assert_eq!(
        executor
            .get_file_contents(parent, "/workspace/allowed/state.txt")
            .await?,
        PARENT_CONTENT.as_bytes()
    );
    assert_eq!(owner.audit_records(), 5 * owner.audit_calls_per_tool);
    Ok(child)
}

/// After the restart, the child keeps its edit without repeating recorded audit effects, a fork
/// of the child inherits it, and every audit record names its owner.
async fn the_child_edit_survives_the_restart_and_a_second_fork(
    owner: &NamedForkOwner,
    parent: ForkParent,
    child: OwnedAgentId,
) -> anyhow::Result<()> {
    let executor = &owner.executor;
    let recovered = owner.read_state(&child).await?;
    assert_eq!(recovered.map_err(anyhow::Error::msg)?, CHILD_CONTENT);
    assert_eq!(
        owner.audit_records(),
        6 * owner.audit_calls_per_tool,
        "restart must not repeat recorded audit effects"
    );
    let child_history = executor.get_oplog(&child, OplogIndex::INITIAL).await?;
    let grandchild = executor
        .fork_worker(&child, child_history.last().unwrap().oplog_index)
        .await?;
    let inherited = owner.read_state(&grandchild).await?;
    assert_eq!(inherited.map_err(anyhow::Error::msg)?, CHILD_CONTENT);
    let records = owner.setup.audit_sink.committed.lock().unwrap();
    assert_eq!(records.len(), 7 * owner.audit_calls_per_tool);
    assert_eq!(
        &records[..parent.original_audit_records.len()],
        parent.original_audit_records.as_slice()
    );
    if owner.audited {
        for record in &records[..2] {
            assert_eq!(
                record["owner"]["agentId"],
                parent.parent.agent_id.to_string()
            );
        }
        for record in &records[2..6] {
            assert_eq!(record["owner"]["agentId"], child.agent_id.to_string());
        }
        assert_eq!(
            records[6]["owner"]["agentId"],
            grandchild.agent_id.to_string()
        );
    }
    Ok(())
}

async fn exercise_named_fork_tool_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    caller: &PrecompiledComponent,
    filesystem_tools: &PrecompiledComponent,
    audit: &PrecompiledComponent,
    audited: bool,
    incomplete: bool,
) -> anyhow::Result<()> {
    let mut owner = NamedForkOwner::start(
        last_unique_id,
        deps,
        caller,
        filesystem_tools,
        audit,
        audited,
    )
    .await?;
    let parent = the_parent_writes_through_the_chain(&owner).await?;
    let child = the_fork_replays_the_tool_calls(&owner, &parent, incomplete).await?;

    drop(owner.executor);
    owner.executor = start_with_local_resume_and(
        deps,
        &owner.context,
        named_fork_overrides(&owner.environment_state, owner.audited),
    )
    .await?;

    the_child_edit_survives_the_restart_and_a_second_fork(&owner, parent, child).await
}

/// Waits until the owner is idle and loaded-idle, stops it once its sidecars are disposable,
/// and retires it, so that its next call reconstructs it.
async fn unload_path_policy_owner(
    executor: &TestWorkerExecutor,
    environment_id: EnvironmentId,
    worker_id: &AgentId,
) -> anyhow::Result<()> {
    executor
        .wait_for_status(
            &OwnedAgentId::new(environment_id, worker_id),
            AgentStatus::Idle,
            SETTLE_TIMEOUT,
        )
        .await?;
    let owner = OwnedAgentId::new(environment_id, worker_id);
    let what = "path-policy owner to become loaded-idle";
    within(
        SETTLE_TIMEOUT,
        what,
        poll_until(SETTLE_TIMEOUT, UNLOAD_POLL_INTERVAL, what, || async {
            match executor.worker_eviction_class(&owner).await {
                Some(EvictionClass::LoadedIdle) => Ok(Ok(())),
                class => Ok(Err(format!("eviction class: {class:?}"))),
            }
        }),
    )
    .await??;
    let what = "path-policy owner sidecars to become disposable";
    within(
        SETTLE_TIMEOUT,
        what,
        poll_until(SETTLE_TIMEOUT, UNLOAD_POLL_INTERVAL, what, || async {
            if executor.stop_worker_if_idle(&owner).await? {
                Ok(Ok(()))
            } else {
                Ok(Err("not stopped".to_string()))
            }
        }),
    )
    .await??;
    executor.retire_unloaded_worker(&owner).await?;
    assert!(!executor.worker_is_cached(&owner).await);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn path_1_audit_path_policy_real_file_tool_allows_and_denies(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("filesystem_tools")] filesystem_tools: &PrecompiledComponent,
    #[tagged_as("audit_middleware")] audit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let setup = PathPolicySetup::start(deps, filesystem_tools, audit).await?;
    let fixture =
        ToolCallerFixture::start(deps, last_unique_id, caller, Default::default()).await?;
    let components = PathPolicyComponents {
        filesystem: fixture
            .store_provider(deps, filesystem_tools)
            .await?
            .component,
        audit: fixture
            .executor
            .component_dep(&fixture.context.default_environment_id, audit)
            .store()
            .await?,
    };
    let mut deployment = setup.deployment(fixture.context.account_id, &components);
    setup.install_chain(
        &mut deployment,
        &components,
        "write-file",
        "/workspace",
        "allowed",
    );
    fixture.deploy(deployment);
    let executor = &fixture.executor;

    let worker_id = executor
        .start_agent(
            &fixture.caller.id,
            agent_key!(CALLER_AGENT_TYPE, "path-1-audit-policy"),
        )
        .await?;
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    let caller = callers::account(fixture.context.account_id);
    let definitions = filesystem_definitions(&setup.filesystem_metadata);
    let allowed_content = "allowed-content-must-not-enter-audit";
    let allowed = invoke_filesystem_tool_success(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definitions,
        "write-file",
        write_input("allowed/result.txt", allowed_content),
    )
    .await?;
    assert_eq!(
        allowed,
        SchemaValue::Record {
            fields: vec![
                SchemaValue::Enum { case: 0 },
                SchemaValue::U64(allowed_content.len() as u64)
            ]
        }
    );
    assert_eq!(
        executor
            .get_file_contents(&worker_id, "/workspace/allowed/result.txt")
            .await?,
        allowed_content.as_bytes()
    );

    let denied_path = "denied/result.txt";
    let denied = invoke_filesystem_tool(
        executor,
        &worker_id.agent_id,
        fingerprint,
        caller,
        &definitions,
        "write-file",
        write_input(denied_path, "denied-content-must-not-be-written"),
    )
    .await?;
    assert_path_policy_denied(denied, 1, denied_path)?;
    assert!(
        executor
            .get_file_contents(&worker_id, "/workspace/denied/result.txt")
            .await
            .is_err(),
        "denied invocation must produce zero leaf filesystem effects"
    );

    let records = setup.audit_sink.committed.lock().unwrap();
    assert_eq!(records.len(), 2);
    assert!(
        records
            .iter()
            .any(|record| record["outcome"]["kind"] == "success")
    );
    assert!(records.iter().any(|record| {
        record["outcome"]["kind"] == "error"
            && record["outcome"]["customName"] == "path-policy-denied"
    }));
    let serialized = serde_json::to_string(&*records)?;
    assert!(!serialized.contains(allowed_content));
    assert!(!serialized.contains("denied-content-must-not-be-written"));
    Ok(())
}

/// An owner of [`path_2_two_owner_roots_remain_isolated_after_reconstruction`], with its own
/// caller component and path-policy base.
struct PathOwner {
    environment_id: EnvironmentId,
    worker_id: OwnedAgentId,
    fingerprint: AgentFingerprint,
    caller: Caller,
    base: String,
    content: String,
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn path_2_two_owner_roots_remain_isolated_after_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("filesystem_tools")] filesystem_tools: &PrecompiledComponent,
    #[tagged_as("audit_middleware")] audit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let setup = PathPolicySetup::start(deps, filesystem_tools, audit).await?;
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::default().with_environment_state(&environment_state),
    )
    .await?;
    let definitions = filesystem_definitions(&setup.filesystem_metadata);
    let components = PathPolicyComponents {
        filesystem: executor
            .component_dep(&context.default_environment_id, filesystem_tools)
            .store()
            .await?,
        audit: executor
            .component_dep(&context.default_environment_id, audit)
            .store()
            .await?,
    };
    let mut owners = Vec::new();
    for (owner_name, base, content) in [
        ("path-owner-a", "/workspace/owner-a", "owner-a-content"),
        ("path-owner-b", "/workspace/owner-b", "owner-b-content"),
    ] {
        let caller_component_name = format!("golem-it:{owner_name}");
        let caller_component = executor
            .component_dep(&context.default_environment_id, caller)
            .name(&caller_component_name)
            .unique()
            .store()
            .await?;
        let mut deployment = setup.deployment(context.account_id, &components);
        for tool_name in ["write-file", "read-file"] {
            setup.install_chain(&mut deployment, &components, tool_name, base, "durable");
        }
        environment_state.set_tool_deployment(
            context.default_environment_id,
            caller_component.id,
            caller_component.revision,
            Some(deployment),
        );
        let worker_id = executor
            .start_agent(
                &caller_component.id,
                agent_key!(CALLER_AGENT_TYPE, owner_name),
            )
            .await?;
        let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
        let caller = callers::account(context.account_id);
        invoke_filesystem_tool_success(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &definitions,
            "write-file",
            write_input("durable/state.txt", content),
        )
        .await?;
        owners.push(PathOwner {
            environment_id: context.default_environment_id,
            worker_id,
            fingerprint,
            caller,
            base: base.to_string(),
            content: content.to_string(),
        });
    }

    for reconstruction_pass in [false, true] {
        for index in [1_usize, 0_usize] {
            let owner = &owners[index];
            let own = invoke_filesystem_tool_success(
                &executor,
                &owner.worker_id.agent_id,
                owner.fingerprint,
                owner.caller.clone(),
                &definitions,
                "read-file",
                read_input("durable/state.txt"),
            )
            .await?;
            assert_read_content(own, &owner.content);

            let other_base = &owners[1 - index].base;
            let other_path = format!("{other_base}/durable/state.txt");
            let denied = invoke_filesystem_tool(
                &executor,
                &owner.worker_id.agent_id,
                owner.fingerprint,
                owner.caller.clone(),
                &definitions,
                "read-file",
                read_input(&other_path),
            )
            .await?;
            assert_path_policy_denied(denied, 0, &other_path)?;
            assert_eq!(
                executor
                    .get_file_contents(
                        &owner.worker_id,
                        &format!("{}/durable/state.txt", owner.base)
                    )
                    .await?,
                owner.content.as_bytes()
            );
        }
        if !reconstruction_pass {
            for owner in &owners {
                unload_path_policy_owner(
                    &executor,
                    owner.environment_id,
                    &owner.worker_id.agent_id,
                )
                .await?;
            }
        }
    }

    for owner in &owners {
        let metadata = executor.get_worker_metadata(&owner.worker_id).await?;
        assert_eq!(metadata.environment_id, owner.environment_id);
        assert_eq!(metadata.fingerprint, owner.fingerprint);
        let oplog = executor
            .get_oplog(&owner.worker_id, OplogIndex::INITIAL)
            .await?;
        assert!(
            oplog.iter().any(|entry| {
                matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
            })
        );
    }
    let records = setup.audit_sink.committed.lock().unwrap();
    assert_eq!(records.len(), 10);
    for owner in &owners {
        assert_eq!(
            records
                .iter()
                .filter(|record| record["owner"]["agentId"] == owner.worker_id.agent_id.to_string())
                .count(),
            5,
            "Audit must attribute every allowed and denied outcome to its durable owner"
        );
        let serialized = serde_json::to_string(&*records)?;
        assert!(!serialized.contains(&owner.base));
        assert!(!serialized.contains(&owner.content));
    }
    Ok(())
}
