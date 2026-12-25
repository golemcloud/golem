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

use anyhow::Context;
use axum::Router;
use axum::routing::{get, post};
use bytes::Bytes;
use golem_client::api::{RegistryServiceClient, WorkerClient};
use golem_common::model::agent::{
    AgentMode, AgentTypeName, OwnedAgentId, OwnerKind, ParsedAgentKey,
};
use golem_common::model::component::{
    AgentTypeProvisionConfigUpdate, ComponentDto, PluginGrantSource, PluginInstallation,
    PluginInstallationAction, PluginInstallationSource, PluginInstallationUpdate, PluginPriority,
    PluginUninstallation,
};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::{
    PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryWithIndex,
};
use golem_common::model::{AgentStatus, OplogIndex};
use golem_common::{agent_key, data_value};
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{
    EnvBasedTestDependencies, TestDependencies, WorkerExecutorClusterControl,
    WorkerExecutorClusterControlStub,
};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::OplogView;
use golem_test_framework::oplog_processor::{
    CallerRecord, CallerRoleRecord, OplogProcessorCallbacks, PrincipalRecord,
};
use integration_tests::oplog_processors::{
    StandaloneToolOptions, StandaloneToolProcessors, finished_indices,
};
use integration_tests::registry::{OplogProcessorPlugin, env_path, share_permissions};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use test_r::{inherit_test_dep, test};
use tokio::task::JoinSet;

inherit_test_dep!(EnvBasedTestDependencies);
inherit_test_dep!(WorkerExecutorClusterControlStub);

/// How long a test waits for the processor callbacks and for the oplog completions behind them.
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(120);

/// The waits of the tests that may compile the agent and the processor components cold. The
/// processor embeds the large wit-bindgen generated `oplog-entry` lifting code, whose cold
/// compilation exceeds [`CALLBACK_TIMEOUT`].
const COLD_COMPILE_TIMEOUT: Duration = Duration::from_secs(300);

/// How long an agent may take to become idle or running again after a crash or a restart.
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(60);

/// How long an agent may take to become idle after an automatic update.
const UPDATE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a test waits to see that no further callbacks arrive.
const NO_REDELIVERY_WINDOW: Duration = Duration::from_secs(15);

/// How long the standalone-tool test waits for late callbacks before it reads them.
const QUIET_WINDOW: Duration = Duration::from_secs(5);

/// How long the executors may take to stop, in milliseconds.
const EXECUTOR_KILL_TIMEOUT_MS: u64 = 60_000;

/// The items that most tests add to their `Repository` agent.
const ITEMS: [(&str, &str); 3] = [
    ("G1000", "Golem T-Shirt M"),
    ("G1001", "Golem Cloud Subscription 1y"),
    ("G1002", "Mud Golem"),
];

/// The function names that a processor receives for the agent initialization and the [`ITEMS`].
const INIT_AND_THREE_ADDS: [&str; 4] = ["agent-initialization", "add", "add", "add"];

const INIT_AND_FOUR_ADDS: [&str; 5] = ["agent-initialization", "add", "add", "add", "add"];

// ============================================================================
// Helpers
// ============================================================================

/// Stores the `it:agent-counters` component with the processor installed on its `Repository`
/// agent type, as `processor-0`, posting to `callbacks`.
async fn counters_with_processor(
    user: &TestUserContext<EnvBasedTestDependencies>,
    env: &EnvironmentId,
    processor: &OplogProcessorPlugin,
    callbacks: &OplogProcessorCallbacks,
) -> anyhow::Result<ComponentDto> {
    user.component(env, "it_agent_counters_release")
        .name("it:agent-counters")
        .with_parametrized_plugin(
            "Repository",
            &processor.grant.id,
            0,
            callbacks.plugin_parameters(),
        )
        .store()
        .await
}

/// Adds each `(id, name)` item to the `Repository` agent `repo_id`, one call at a time.
async fn add_items(
    user: &TestUserContext<EnvBasedTestDependencies>,
    component: &ComponentDto,
    repo_id: &ParsedAgentKey,
    items: &[(&str, &str)],
) -> anyhow::Result<()> {
    for (id, name) in items {
        user.invoke_and_await_agent(
            component,
            repo_id,
            "add",
            data_value!(id.to_string(), name.to_string()),
        )
        .await?;
    }
    Ok(())
}

/// The plugin updates of the `Repository` agent type that apply `action`.
fn repository_plugin_update(
    action: PluginInstallationAction,
) -> BTreeMap<AgentTypeName, AgentTypeProvisionConfigUpdate> {
    BTreeMap::from([(
        AgentTypeName("Repository".to_string()),
        AgentTypeProvisionConfigUpdate {
            plugin_updates: vec![action],
            ..Default::default()
        },
    )])
}

/// Finds the oplog processor agents that the plugin checkpoints of the user worker's oplog
/// name as their targets, so they can be crashed individually.
async fn find_plugin_workers(
    user: &(impl TestDsl + Send + Sync + ?Sized),
    user_worker_id: &OwnedAgentId,
) -> Vec<OwnedAgentId> {
    let oplog = user
        .get_oplog(user_worker_id, OplogIndex::INITIAL)
        .await
        .unwrap_or_else(|e| {
            tracing::warn!("Failed to read the user worker oplog: {e}");
            Vec::new()
        });
    let mut targets = Vec::new();
    for entry in oplog {
        if let PublicOplogEntry::OplogProcessorCheckpoint(checkpoint) = entry.entry {
            let target =
                OwnedAgentId::new(user_worker_id.environment_id, &checkpoint.target_agent_id);
            if !targets.contains(&target) {
                targets.push(target);
            }
        }
    }
    targets
}

/// Crashes the user worker and all discovered plugin workers via simulated_crash.
async fn crash_user_and_plugin_workers(
    user: &(impl TestDsl + Send + Sync + ?Sized),
    user_worker_id: &OwnedAgentId,
) {
    // Discover plugin workers first (before crashing anything)
    let plugin_workers = find_plugin_workers(user, user_worker_id).await;
    tracing::info!(
        "Crashing user worker {user_worker_id} and {} plugin worker(s): {:?}",
        plugin_workers.len(),
        plugin_workers,
    );

    // Crash the user worker
    if let Err(e) = user.simulated_crash(user_worker_id).await {
        tracing::warn!("simulated_crash failed for user worker {user_worker_id}: {e}");
    }

    // Crash all plugin workers
    for wid in &plugin_workers {
        if let Err(e) = user.simulated_crash(wid).await {
            tracing::warn!("simulated_crash failed for plugin worker {wid}: {e}");
        }
    }
}

/// Crashes the user worker and its plugin workers, and waits until the user worker is idle or
/// running again.
async fn crash_and_recover(
    user: &TestUserContext<EnvBasedTestDependencies>,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<()> {
    crash_user_and_plugin_workers(user, worker_id).await;
    user.wait_for_statuses(
        worker_id,
        &[AgentStatus::Idle, AgentStatus::Running],
        RECOVERY_TIMEOUT,
    )
    .await?;
    Ok(())
}

/// Stops every executor and waits until they are gone.
async fn kill_executors(cluster_control: &WorkerExecutorClusterControlStub) -> anyhow::Result<()> {
    cluster_control
        .kill_all_and_wait(EXECUTOR_KILL_TIMEOUT_MS)
        .await
        .map_err(anyhow::Error::msg)
}

// ============================================================================
// E1 + E2: Basic delivery + oplog verification
// ============================================================================

#[test]
#[tracing::instrument]
async fn oplog_processor(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let callbacks = OplogProcessorCallbacks::start().await?;
    let processor = OplogProcessorPlugin::register(&user, &env.id, "oplog-processor-1").await?;
    let component = counters_with_processor(&user, &env.id, &processor, &callbacks).await?;

    let repo_id = agent_key!("Repository", "worker1");
    let worker_id = user.start_agent(&component.id, repo_id.clone()).await?;
    add_items(&user, &component, &repo_id, &ITEMS).await?;

    // Phase 1: wait for the worker oplog to show all 4 completed invocations
    // (1 agent-initialization + 3 add calls).
    //
    // This is the first oplog-processor test to run in the group, so it pays the
    // cold compilation cost of both the agent component and the oplog-processor
    // plugin component.
    callbacks
        .wait_for_oplog_completions(&user, &worker_id, 4, COLD_COMPILE_TIMEOUT)
        .await?;

    // E1: Wait for callbacks and verify function names + unique oplog indices
    let batches = callbacks
        .wait_for_invocations(4, COLD_COMPILE_TIMEOUT)
        .await?;
    assert_eq!(
        batches.function_names(),
        INIT_AND_THREE_ADDS,
        "Function names mismatch"
    );
    batches.assert_unique_oplog_indices();

    // The processor sees the calling account in both roles of the REST invocations.
    let account = CallerRoleRecord {
        kind: "account".to_string(),
        subject: Some(format!("account:{}", user.account_id)),
    };
    let adds = batches
        .iter()
        .flat_map(|batch| batch.invocations.iter())
        .filter(|invocation| invocation.fn_name == "add" && invocation.original_caller.is_some())
        .collect::<Vec<_>>();
    assert!(
        !adds.is_empty(),
        "no invocation with a caller in {batches:?}"
    );
    for invocation in adds {
        assert_eq!(invocation.original_caller.as_ref(), Some(&account));
        assert_eq!(invocation.immediate_caller.as_ref(), Some(&account));
    }

    // E2: Verify oplog entries exist for the worker
    let oplog = user.get_oplog(&worker_id, OplogIndex::from_u64(0)).await?;
    assert!(!oplog.is_empty(), "Worker oplog should not be empty");

    assert_processor_targets_are_owned_by_the_processor(&user, &worker_id).await
}

/// The first dispatch resolves a local target through the real per-executor plugin service.
/// Its persisted identity must be the processor owner, not an untyped component agent.
async fn assert_processor_targets_are_owned_by_the_processor(
    user: &TestUserContext<EnvBasedTestDependencies>,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<()> {
    let targets = find_plugin_workers(user, worker_id).await;
    assert!(
        !targets.is_empty(),
        "the plugin must have a persisted target"
    );
    for target in &targets {
        // Processor IDs are not agent addresses in the public metadata API.
        // Read the persisted owner identity from the target's Create entry instead.
        let target_oplog = user.get_oplog(target, OplogIndex::INITIAL).await?;
        let PublicOplogEntry::Create(parameters) = &target_oplog[0].entry else {
            panic!("processor target has no Create entry")
        };
        assert_eq!(parameters.owner_kind, OwnerKind::OplogProcessor);
        assert_eq!(parameters.agent_mode, AgentMode::Durable);
        assert!(target_oplog.iter().any(|entry| matches!(
            &entry.entry,
            PublicOplogEntry::AgentInvocationStarted(parameters)
                if matches!(parameters.invocation, PublicAgentInvocation::ProcessOplogEntries(_))
        )));
        assert!(
            !target_oplog.iter().any(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationStarted(parameters)
                    if matches!(parameters.invocation, PublicAgentInvocation::AgentInitialization(_))
            )),
            "processor dispatch must not run an agent constructor"
        );
    }
    Ok(())
}

// ============================================================================
// The caller of a batch: the installing account and the processed agent
// ============================================================================

/// One account owns the environment and creates the agent. Another account installs the
/// processor in that environment. Every batch runs with the installing account as the original
/// caller and the processed agent as the immediate caller, as the processor guest observes it.
#[test]
#[tracing::instrument]
async fn oplog_processor_runs_as_the_installer_and_the_processed_agent(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    assert_batches_run_as_the_installer(deps, false).await
}

/// The owner of the environment changes the priority and the parameters of a processor that
/// another account installed. The installing account stays the installer: the component still
/// names it, and every batch still runs with it as the original caller.
#[test]
#[tracing::instrument]
async fn oplog_processor_keeps_its_installer_when_another_account_updates_it(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    assert_batches_run_as_the_installer(deps, true).await
}

/// The account `installer` installs the processor on a component of the account `owner`. With
/// `owner_updates_the_installation`, the owner then changes the installation. The processor guest
/// must observe the installer as the original caller of every batch.
async fn assert_batches_run_as_the_installer(
    deps: &EnvBasedTestDependencies,
    owner_updates_the_installation: bool,
) -> anyhow::Result<()> {
    let owner = deps.user().await?;
    let (_, env) = owner.app_and_env().await?;
    let installer = deps.user().await?;

    let environment = env_path(&owner, &env);
    let grantee = installer.account_email.as_str();
    share_permissions(
        &owner,
        &installer,
        "plugin-installer-access",
        vec![
            format!("environment({environment}) @ {grantee} : view :"),
            format!("environment({environment}) @ {grantee} : view-deployment-plan :"),
            format!("environment({environment}) @ {grantee} : deploy :"),
            format!("component({environment}/*) @ {grantee} : create : *"),
            format!("component({environment}/*) @ {grantee} : view : *"),
            format!("component({environment}/*) @ {grantee} : update : *"),
            format!("environment.plugin-grant({environment}) @ {grantee} : create : *"),
            format!("environment.plugin-grant({environment}) @ {grantee} : view : *"),
        ],
    )
    .await?;

    let callbacks = OplogProcessorCallbacks::start().await?;
    let processor =
        OplogProcessorPlugin::register(&installer, &env.id, "oplog-processor-caller").await?;
    let unplugged_component = owner
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;
    let component = installer
        .update_component_with(
            &unplugged_component.id,
            unplugged_component.revision,
            None,
            Some(repository_plugin_update(PluginInstallationAction::Install(
                PluginInstallation {
                    installation_name: "processor".to_string(),
                    source: PluginInstallationSource::Grant(PluginGrantSource {
                        environment_plugin_grant_id: processor.grant.id,
                    }),
                    priority: PluginPriority(0),
                    parameters: callbacks.plugin_parameters(),
                },
            ))),
            Vec::new(),
        )
        .await?;

    let component = if owner_updates_the_installation {
        let updated = owner
            .update_component_with(
                &component.id,
                component.revision,
                None,
                Some(repository_plugin_update(PluginInstallationAction::Update(
                    PluginInstallationUpdate {
                        installation_name: "processor".to_string(),
                        refresh_component: false,
                        new_priority: Some(PluginPriority(1)),
                        new_parameters: Some(BTreeMap::from([
                            (
                                "callback-url".to_string(),
                                serde_json::json!(callbacks.url()).to_string(),
                            ),
                            (
                                "settings".to_string(),
                                serde_json::json!({"batchLimit": 9, "labels": ["updated"]})
                                    .to_string(),
                            ),
                        ])),
                    },
                ))),
                Vec::new(),
            )
            .await?;
        // The update is in effect, and it did not change the installer.
        let plugins = &updated.metadata.agent_type_provision_configs
            [&AgentTypeName("Repository".to_string())]
            .plugins;
        assert_eq!(plugins.len(), 1, "{plugins:?}");
        assert_eq!(plugins[0].priority, PluginPriority(1));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&plugins[0].parameters["settings"])?,
            serde_json::json!({"batchLimit": 9, "labels": ["updated"]})
        );
        assert_eq!(plugins[0].installed_by, installer.account_id);
        updated
    } else {
        component
    };

    let repo_id = agent_key!("Repository", "installer-caller");
    let worker_id = owner.start_agent(&component.id, repo_id.clone()).await?;
    add_items(&owner, &component, &repo_id, &ITEMS[..1]).await?;

    let batches = callbacks
        .wait_for_invocations(2, COLD_COMPILE_TIMEOUT)
        .await?;
    let expected = CallerRecord {
        original: PrincipalRecord {
            kind: "account".to_string(),
            account_id: Some(installer.account_id.0.to_string()),
            agent_id: None,
        },
        immediate: PrincipalRecord {
            kind: "agent".to_string(),
            account_id: None,
            agent_id: Some(worker_id.agent_id.to_string()),
        },
    };
    for batch in batches.iter() {
        assert_eq!(batch.source_worker_id, worker_id.agent_id.to_string());
        assert_eq!(batch.caller, expected);
    }

    Ok(())
}

// ============================================================================
// P3 host-call entries: delivery + enrichment of Start/End/Cancelled + payloads
// ============================================================================

/// The HTTP-tests component with the processor installed on its `HttpClient2` and `HttpClient4`
/// agent types, and the local server that their P3 HTTP calls reach.
struct P3Fixture {
    user: TestUserContext<EnvBasedTestDependencies>,
    component: ComponentDto,
    callbacks: OplogProcessorCallbacks,
    http_server: LocalHttpServer,
}

impl P3Fixture {
    async fn new(deps: &EnvBasedTestDependencies) -> anyhow::Result<Self> {
        let user = deps.user().await?;
        let (_, env) = user.app_and_env().await?;
        let callbacks = OplogProcessorCallbacks::start().await?;

        // HTTP server serving the source worker's P3 HTTP calls
        let http_server = LocalHttpServer::serve(
            Router::new()
                .route(
                    "/post-example",
                    post(move |_body: Bytes| async move {
                        "{ \"percentage\": 0.25, \"message\": \"response message\" }".to_string()
                    }),
                )
                .route(
                    "/big-byte-array",
                    get(move || async move { vec![42u8; 1024 * 1024] }),
                )
                .route(
                    "/delayed-response",
                    post(move |_body: Bytes| async move {
                        // Delay the response headers longer than the guest's
                        // cancellation timer, so the pending non-idempotent POST
                        // send is always cancelled mid-flight
                        tokio::time::sleep(Duration::from_secs(300)).await;
                        "too late".to_string()
                    }),
                ),
        )
        .await?;

        let processor =
            OplogProcessorPlugin::register(&user, &env.id, "oplog-processor-p3").await?;
        let component = user
            .component(&env.id, "golem_it_http_tests_release")
            .name("golem-it:http-tests")
            .with_parametrized_plugin(
                "HttpClient2",
                &processor.grant.id,
                0,
                callbacks.plugin_parameters(),
            )
            .with_parametrized_plugin(
                "HttpClient4",
                &processor.grant.id,
                0,
                callbacks.plugin_parameters(),
            )
            .store()
            .await?;
        Ok(Self {
            user,
            component,
            callbacks,
            http_server,
        })
    }

    async fn start_agent(&self, agent_id: &ParsedAgentKey) -> anyhow::Result<OwnedAgentId> {
        self.user
            .start_agent_with(
                &self.component.id,
                agent_id.clone(),
                self.http_server.env(),
                Vec::new(),
            )
            .await
    }
}

/// The source worker performs P3 HTTP calls (POST with a streamed request body and GET with a
/// streamed body read), producing concurrent-durability `Start`/`End` oplog entries with
/// `typed-schema-value` payloads. The oplog processor plugin receives these entries and calls the
/// host's `enrich-oplog-entries` on every batch (unwrapping the result), so a successful delivery
/// proves both the raw WIT conversion and the public-oplog WIT encoding handle P3 entries.
#[test]
#[tracing::instrument]
async fn oplog_processor_p3_start_end_entries(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let fixture = P3Fixture::new(deps).await?;
    let user = &fixture.user;
    let component = &fixture.component;

    let http_agent_id = agent_key!("HttpClient2");
    let worker_id = fixture.start_agent(&http_agent_id).await?;

    // P3 HTTP POST with a streamed request body
    user.invoke_and_await_agent(component, &http_agent_id, "run", data_value!())
        .await?;

    // P3 HTTP GET with a streamed response body read
    user.invoke_and_await_agent(component, &http_agent_id, "slow_body_stream", data_value!())
        .await?;

    // The worker's own oplog must contain the concurrent-durability Start/End entries
    // produced by the P3 HTTP host calls, identified by function name and carrying
    // generic typed-schema-value payloads
    let oplog = user.get_oplog(&worker_id, OplogIndex::INITIAL).await?;

    let mut p3_start_indices = HashSet::new();
    for entry in oplog.starts_of("http::client::send") {
        let PublicOplogEntry::Start(params) = &entry.entry else {
            unreachable!("starts_of returns Start entries")
        };
        assert!(
            params.request.is_some(),
            "P3 `http::client::send` Start entry at {} must carry a typed-schema-value request payload",
            entry.oplog_index
        );
        p3_start_indices.insert(entry.oplog_index.as_u64());
    }
    assert!(
        !p3_start_indices.is_empty(),
        "Expected P3 `http::client::send` Start entries in the source worker oplog"
    );

    let mut p3_end_indices = HashSet::new();
    for entry in &oplog {
        if let PublicOplogEntry::End(params) = &entry.entry
            && p3_start_indices.contains(&params.start_index.as_u64())
        {
            assert!(
                params.response.is_some(),
                "P3 `http::client::send` End entry at {} must carry a typed-schema-value response payload",
                entry.oplog_index
            );
            p3_end_indices.insert(entry.oplog_index.as_u64());
        }
    }
    assert_eq!(
        p3_end_indices.len(),
        p3_start_indices.len(),
        "Every P3 `http::client::send` Start entry must have a matching End entry"
    );

    // Wait for the plugin to receive and process all completed invocations
    // (agent-initialization + run + slow_body_stream). Delivery requires the plugin's
    // enrich-oplog-entries call to succeed on every batch, including batches containing the P3
    // Start/End entries and their payloads.
    fixture
        .callbacks
        .wait_for_oplog_completions(user, &worker_id, 3, COLD_COMPILE_TIMEOUT)
        .await?;
    let batches = fixture
        .callbacks
        .wait_for_invocations(3, COLD_COMPILE_TIMEOUT)
        .await?
        .from_source(&worker_id.agent_id.to_string());
    assert_eq!(
        batches.function_names(),
        ["agent-initialization", "run", "slow_body_stream"],
        "Function names mismatch"
    );
    batches.assert_unique_oplog_indices();

    // Cross-check the plugin's post-enrichment evidence against the source
    // worker's oplog: the exact P3 `http::client::send` Start/End entries seen
    // in the oplog must have reached the plugin, survived its
    // `enrich-oplog-entries` call, and carried their typed-schema-value payloads
    let durable_evidence: Vec<_> = batches
        .iter()
        .flat_map(|b| b.durable_entries.iter())
        .collect();

    let enriched_p3_starts: HashSet<u64> = durable_evidence
        .iter()
        .filter(|e| {
            e.kind == "start" && e.function_name.as_deref() == Some("http::client::send")
        })
        .map(|e| {
            assert!(
                e.has_payload,
                "Enriched P3 `http::client::send` Start entry at {} seen by the plugin must carry a request payload",
                e.oplog_index
            );
            e.oplog_index
        })
        .collect();
    assert_eq!(
        enriched_p3_starts, p3_start_indices,
        "The plugin must observe exactly the P3 `http::client::send` Start entries present in the source oplog after enrichment"
    );

    let enriched_p3_ends: HashSet<u64> = durable_evidence
        .iter()
        .filter(|e| {
            e.kind == "end" && e.start_index.is_some_and(|si| p3_start_indices.contains(&si))
        })
        .map(|e| {
            assert!(
                e.has_payload,
                "Enriched P3 `http::client::send` End entry at {} seen by the plugin must carry a response payload",
                e.oplog_index
            );
            e.oplog_index
        })
        .collect();
    assert_eq!(
        enriched_p3_ends, p3_end_indices,
        "The plugin must observe exactly the P3 `http::client::send` End entries present in the source oplog after enrichment"
    );

    Ok(())
}

/// A worker cancels a pending non-idempotent P3 POST (a cancellable `http::client::send` durable
/// call), producing a durable-call `Cancelled` oplog entry. The oplog processor plugin must
/// receive it after its `enrich-oplog-entries` call, together with the `Start` entry and its
/// payload.
#[test]
#[tracing::instrument]
async fn oplog_processor_p3_cancelled_entry(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let fixture = P3Fixture::new(deps).await?;
    let user = &fixture.user;

    let cancel_agent_id = agent_key!("HttpClient4");
    let cancel_worker_id = fixture.start_agent(&cancel_agent_id).await?;
    let cancel_result = user
        .invoke_and_await_agent(
            &fixture.component,
            &cancel_agent_id,
            "post_and_cancel_before_response",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(cancel_result, "cancelled-before-response");

    // The cancel worker's oplog must contain the P3 `http::client::send` Start
    // and a matching `Cancelled` entry for the dropped POST. Wait for both of
    // its completed invocations first (agent-initialization +
    // post_and_cancel_before_response) so the cancellation drain is committed.
    fixture
        .callbacks
        .wait_for_oplog_completions(user, &cancel_worker_id, 2, COLD_COMPILE_TIMEOUT)
        .await?;

    let cancel_oplog = user
        .get_oplog(&cancel_worker_id, OplogIndex::INITIAL)
        .await?;

    let p3_cancel_start_indices: HashSet<u64> = cancel_oplog
        .starts_of("http::client::send")
        .into_iter()
        .map(|entry| {
            let PublicOplogEntry::Start(params) = &entry.entry else {
                unreachable!("starts_of returns Start entries")
            };
            assert!(
                params.request.is_some(),
                "P3 `http::client::send` Start entry at {} in the cancel worker oplog must carry a typed-schema-value request payload",
                entry.oplog_index
            );
            entry.oplog_index.as_u64()
        })
        .collect();
    assert!(
        !p3_cancel_start_indices.is_empty(),
        "Expected a P3 `http::client::send` Start entry in the cancel worker oplog"
    );

    let p3_cancelled_start_indices: HashSet<u64> = cancel_oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Cancelled(params)
                if p3_cancel_start_indices.contains(&params.start_index.as_u64()) =>
            {
                Some(params.start_index.as_u64())
            }
            _ => None,
        })
        .collect();
    assert!(
        !p3_cancelled_start_indices.is_empty(),
        "Expected a `Cancelled` entry matching a P3 `http::client::send` Start in the cancel worker oplog"
    );

    let cancel_batches = fixture
        .callbacks
        .wait_for_invocations(2, COLD_COMPILE_TIMEOUT)
        .await?
        .from_source(&cancel_worker_id.agent_id.to_string());
    assert_eq!(
        cancel_batches.function_names(),
        ["agent-initialization", "post_and_cancel_before_response"],
        "Function names mismatch"
    );
    cancel_batches.assert_unique_oplog_indices();

    // The cancel worker's `Cancelled` entries must also survive enrichment: for
    // every cancelled P3 `http::client::send` Start in its oplog, the plugin
    // must report an enriched `cancelled` entry referencing that Start index
    let enriched_cancelled_starts: HashSet<u64> = cancel_batches
        .iter()
        .flat_map(|b| b.durable_entries.iter())
        .filter(|e| e.kind == "cancelled")
        .filter_map(|e| e.start_index)
        .collect();
    assert!(
        enriched_cancelled_starts.is_superset(&p3_cancelled_start_indices),
        "The plugin must observe enriched `Cancelled` entries for the cancelled P3 `http::client::send` calls \
         (expected start indices {p3_cancelled_start_indices:?}, observed {enriched_cancelled_starts:?})"
    );

    let enriched_cancel_worker_p3_starts: HashSet<u64> = cancel_batches
        .iter()
        .flat_map(|b| b.durable_entries.iter())
        .filter(|e| e.kind == "start" && e.function_name.as_deref() == Some("http::client::send"))
        .map(|e| {
            assert!(
                e.has_payload,
                "Enriched P3 `http::client::send` Start entry at {} seen by the plugin must carry a request payload",
                e.oplog_index
            );
            e.oplog_index
        })
        .collect();
    assert_eq!(
        enriched_cancel_worker_p3_starts, p3_cancel_start_indices,
        "The plugin must observe exactly the P3 `http::client::send` Start entries present in the cancel worker oplog after enrichment"
    );

    Ok(())
}

// ============================================================================
// Existing test: different env after unregistering
// ============================================================================

#[test]
#[tracing::instrument]
async fn oplog_processor_in_different_env_after_unregistering(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user_1 = deps.user().await?;
    let (_, env_1) = user_1.app_and_env().await?;

    let user_2 = deps.user().await?;
    let client_2 = user_2.registry_service_client().await;

    let environment = env_path(&user_1, &env_1);
    let grantee = user_2.account_email.as_str();
    share_permissions(
        &user_1,
        &user_2,
        "plugin-different-env-access",
        vec![
            format!("environment({environment}) @ {grantee} : view :"),
            format!("environment({environment}) @ {grantee} : view-deployment-plan :"),
            format!("environment({environment}) @ {grantee} : deploy :"),
            format!("component({environment}/*) @ {grantee} : create : *"),
            format!("component({environment}/*) @ {grantee} : view : *"),
            format!("environment.plugin-grant({environment}) @ {grantee} : create : *"),
            format!("environment.plugin-grant({environment}) @ {grantee} : view : *"),
            format!("environment.plugin-grant({environment}) @ {grantee} : delete : *"),
        ],
    )
    .await?;

    let callbacks = OplogProcessorCallbacks::start().await?;
    let processor = OplogProcessorPlugin::register(&user_2, &env_1.id, "oplog-processor-1").await?;
    let component = counters_with_processor(&user_1, &env_1.id, &processor, &callbacks).await?;

    client_2
        .delete_environment_plugin_grant(&processor.grant.id.0)
        .await?;
    client_2.delete_plugin(&processor.plugin.id.0).await?;

    let repo_id = agent_key!("Repository", "worker1");
    let worker_id = user_1.start_agent(&component.id, repo_id.clone()).await?;
    add_items(&user_1, &component, &repo_id, &ITEMS).await?;

    // Phase 1: wait for the worker oplog to show all 4 completed invocations
    // (1 agent-initialization + 3 add calls)
    callbacks
        .wait_for_oplog_completions(&user_1, &worker_id, 4, CALLBACK_TIMEOUT)
        .await?;

    // Phase 2: wait for the oplog processor callbacks to arrive
    let batches = callbacks.wait_for_invocations(4, CALLBACK_TIMEOUT).await?;
    assert_eq!(
        batches.function_names(),
        INIT_AND_THREE_ADDS,
        "Function names mismatch"
    );
    batches.assert_unique_oplog_indices();

    Ok(())
}

#[test]
#[tracing::instrument]
#[test_r::timeout("4m")]
async fn standalone_tool_oplog_processors_exclude_component_baseline(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let processors =
        StandaloneToolProcessors::deploy(&user, &env.id, StandaloneToolOptions::default()).await?;

    let response = processors
        .invoke_no_stream(deps, &user, "processor-recipients", "await")
        .await?;
    let invocation_id = response
        .invocation_id
        .context("standalone invocation receipt")?;
    anyhow::ensure!(
        response.status.is_success(),
        "standalone invocation returned {}: {}",
        response.status,
        response.body
    );
    let result = processors
        .completed_result_json(deps, &user, &invocation_id)
        .await?;
    assert!(
        result.contains("no-stream:processor-recipients"),
        "{result}"
    );

    processors
        .tool
        .wait_for_invocations(1, CALLBACK_TIMEOUT)
        .await?;
    processors
        .middleware
        .wait_for_invocations(1, CALLBACK_TIMEOUT)
        .await?;
    tokio::time::sleep(QUIET_WINDOW).await;
    let tool = processors.tool.batches();
    let middleware = processors.middleware.batches();
    assert_eq!(
        tool.function_names(),
        ["external-tool"],
        "Function names mismatch"
    );
    assert_eq!(
        middleware.function_names(),
        ["external-tool"],
        "Function names mismatch"
    );
    tool.assert_unique_oplog_indices();
    middleware.assert_unique_oplog_indices();
    assert_eq!(tool[0].source_worker_id, middleware[0].source_worker_id);
    assert_eq!(tool[0].agent_type, None);
    let source = OwnedAgentId {
        environment_id: env.id,
        agent_id: tool[0].source_worker_id.parse()?,
    };
    let oplog = StandaloneToolProcessors::source_oplog(deps, &source).await?;
    let PublicOplogEntry::Create(create) = &oplog[0].entry else {
        panic!("standalone source has no Create entry")
    };
    assert_eq!(create.owner_kind, OwnerKind::StandaloneTool);
    assert_eq!(
        create.standalone_tool.as_ref().unwrap().invocation_id,
        invocation_id.id()
    );
    assert_eq!(
        create
            .initial_active_plugins
            .iter()
            .map(|plugin| plugin.installation_name.as_str())
            .collect::<HashSet<_>>(),
        HashSet::from([
            processors.tool_installation.installation_name.as_str(),
            processors
                .middleware_installation
                .installation_name
                .as_str(),
        ])
    );
    let finishes = finished_indices(&oplog);
    for batches in [&tool, &middleware] {
        assert!(batches.iter().all(|batch| {
            batch.source_worker_id == tool[0].source_worker_id && batch.agent_type.is_none()
        }));
        assert_eq!(batches.invocation_indices(), finishes);
    }
    assert!(
        processors.baseline.batches().is_empty(),
        "component baseline must not receive standalone tool entries"
    );
    Ok(())
}

// ============================================================================
// E3: Executor crash after confirmed flush — no entry loss or duplicates
// ============================================================================

/// How long the test waits after the confirmed delivery, to let any async confirmation complete.
const CONFIRMATION_SETTLE: Duration = Duration::from_secs(2);

#[test]
#[tracing::instrument]
async fn oplog_processor_crash_after_confirmed_flush(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let callbacks = OplogProcessorCallbacks::start().await?;
    let processor = OplogProcessorPlugin::register(&user, &env.id, "oplog-processor-1").await?;
    let component = counters_with_processor(&user, &env.id, &processor, &callbacks).await?;

    let repo_id = agent_key!("Repository", "worker1");
    let worker_id = user.start_agent(&component.id, repo_id.clone()).await?;
    add_items(&user, &component, &repo_id, &ITEMS).await?;

    // Phase 1: wait for the worker oplog to show all 4 completed invocations
    // (1 agent-initialization + 3 add calls).
    // This is only a readiness/diagnostic step; callback receipt remains the
    // semantic pre-crash gate.
    callbacks
        .wait_for_oplog_completions(&user, &worker_id, 4, CALLBACK_TIMEOUT)
        .await?;

    // Phase 2: wait for the oplog processor callbacks to arrive — this is the
    // real pre-crash confirmation gate (confirmed external delivery).
    callbacks.wait_for_invocations(4, CALLBACK_TIMEOUT).await?;
    tokio::time::sleep(CONFIRMATION_SETTLE).await;

    crash_and_recover(&user, &worker_id).await?;

    // Invoke once more after recovery
    add_items(&user, &component, &repo_id, &[("G1003", "Post-crash item")]).await?;

    let batches = callbacks.wait_for_invocations(5, CALLBACK_TIMEOUT).await?;
    assert_eq!(
        batches.function_names(),
        INIT_AND_FOUR_ADDS,
        "Function names mismatch"
    );
    batches.assert_unique_oplog_indices();

    Ok(())
}

// ============================================================================
// E4: Stress test — crash recovery delivers all completed invocations
// ============================================================================
//
// This test verifies the oplog processor plugin's delivery guarantees under
// crash conditions.
//
// Tests that the oplog processor delivers every persisted oplog entry exactly
// once, even when worker crashes cause in-memory buffers to be lost.
//
// The ForwardingOplog buffers entries in memory and flushes on commit-count
// threshold (plugin_max_commit_count) or a timer (plugin_max_elapsed_time).
//
// Strategy:
//  1. Set up worker with oplog processor plugin using default thresholds.
//     Do an initial invocation so the worker is established and the plugin
//     has delivered at least one batch (agent-initialization).
//  2. Restart executor(s) with very high flush thresholds (effectively
//     disabling automatic flushing). This ensures entries accumulate in
//     the ForwardingOplog's in-memory buffer during crash rounds.
//  3. Run CRASH_ROUNDS rounds: each round does INVOCATIONS_PER_ROUND
//     synchronous invoke_and_await calls (entries persist in oplog but
//     buffer in memory without flushing), then crashes both user and
//     plugin workers (losing the in-memory buffer).
//  4. After all crash rounds, restart executor(s) with default thresholds
//     again. Do final invocations to trigger activity.
//  5. Assert: no duplicate oplog indices, and every completed add in
//     the oplog has exactly one callback delivery.
//
// This test verifies that recovery replays previously-persisted oplog
// entries, so no callbacks are lost even when in-memory buffers are
// discarded by crashes.

/// How long the stress test gives the plugin worker to process the initial batches.
const INITIAL_BATCH_SETTLE: Duration = Duration::from_secs(10);

/// How long the stress test waits for all callbacks. After it, the test checks whatever arrived.
const STRESS_DELIVERY_TIMEOUT: Duration = Duration::from_secs(90);

#[test]
#[tracing::instrument]
async fn oplog_processor_crash_stress(
    deps: &EnvBasedTestDependencies,
    cluster_control: &WorkerExecutorClusterControlStub,
) -> anyhow::Result<()> {
    const CRASH_ROUNDS: usize = 5;
    const INVOCATIONS_PER_ROUND: usize = 2;

    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let callbacks = OplogProcessorCallbacks::start().await?;
    let processor =
        OplogProcessorPlugin::register(&user, &env.id, "oplog-processor-stress").await?;
    let component = counters_with_processor(&user, &env.id, &processor, &callbacks).await?;

    let repo_id = agent_key!("Repository", "worker1");
    let worker_id = user.start_agent(&component.id, repo_id.clone()).await?;

    // Phase 1: Initial invocations with default thresholds — establishes the
    // worker and generates oplog entries that will be flushed to the plugin.
    for i in 0..3 {
        user.invoke_and_await_agent(
            &component,
            &repo_id,
            "add",
            data_value!(format!("INIT{i}"), format!("Initial Item {i}")),
        )
        .await?;
    }

    tokio::time::sleep(INITIAL_BATCH_SETTLE).await;

    // Phase 2: Restart executor(s) with very high flush thresholds to disable
    // automatic flushing. Entries will accumulate in ForwardingOplog's in-memory
    // buffer and never be sent to the plugin worker.
    tracing::info!("Restarting executor(s) with high flush thresholds...");
    kill_executors(cluster_control).await?;
    cluster_control
        .restart_all_with_env_vars(vec![
            (
                "GOLEM_ADVANCED__WORKER_EXECUTOR__OPLOG__PLUGIN_MAX_COMMIT_COUNT".to_string(),
                "100000".to_string(),
            ),
            (
                "GOLEM_ADVANCED__WORKER_EXECUTOR__OPLOG__PLUGIN_MAX_ELAPSED_TIME".to_string(),
                "3600s".to_string(),
            ),
        ])
        .await;
    user.wait_for_statuses(
        &worker_id,
        &[AgentStatus::Idle, AgentStatus::Running],
        RECOVERY_TIMEOUT,
    )
    .await?;

    // Phase 3: Crash rounds — synchronous invocations (guaranteed to complete
    // and persist in the oplog), but entries buffer in memory without flushing.
    // Crashing both user and plugin workers loses the in-memory buffer.
    for round in 0..CRASH_ROUNDS {
        for i in 0..INVOCATIONS_PER_ROUND {
            let item_id = format!("R{round}I{i}");
            let item_name = format!("Round {round} Item {i}");
            user.invoke_and_await_agent(
                &component,
                &repo_id,
                "add",
                data_value!(item_id, item_name),
            )
            .await?;
        }

        tracing::info!(
            "Chaos round {round}: crashing workers immediately after {INVOCATIONS_PER_ROUND} synchronous invocations..."
        );
        crash_and_recover(&user, &worker_id).await?;
    }

    // Phase 4: Restart executor(s) with default thresholds so that recovery
    // can replay missed entries and new invocations flush promptly.
    tracing::info!("Restarting executor(s) with default flush thresholds...");
    kill_executors(cluster_control).await?;
    cluster_control.restart_all().await;
    user.wait_for_statuses(
        &worker_id,
        &[AgentStatus::Idle, AgentStatus::Running],
        RECOVERY_TIMEOUT,
    )
    .await?;

    // Final synchronous invocations to trigger activity and flush
    for i in 0..5 {
        user.invoke_and_await_agent(
            &component,
            &repo_id,
            "add",
            data_value!(format!("FINAL{i}"), format!("Final Item {i}")),
        )
        .await?;
    }

    // Phase 5: Wait for all callbacks to arrive.
    // Expected: agent-initialization (1) + initial adds (3) + crash-round adds
    // (CRASH_ROUNDS * INVOCATIONS_PER_ROUND) + final adds (5).
    let expected_total_adds = 3 + (CRASH_ROUNDS * INVOCATIONS_PER_ROUND) + 5;
    let expected_total_callbacks = 1 + expected_total_adds; // +1 for agent-initialization

    // On a timeout the test checks whatever arrived: the assertions below report the loss.
    let batches = callbacks
        .wait_for_invocations(expected_total_callbacks, STRESS_DELIVERY_TIMEOUT)
        .await
        .unwrap_or_else(|_| callbacks.batches());

    let fn_names = batches.function_names();
    let add_count = fn_names.iter().filter(|f| *f == "add").count();
    let unknown_count = fn_names.iter().filter(|f| *f == "unknown").count();
    let init_count = fn_names
        .iter()
        .filter(|f| *f == "agent-initialization")
        .count();

    // Count completed adds in the oplog via AgentInvocationFinished entries,
    // minus 1 for agent-initialization's
    let oplog = user.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let completed_adds_in_oplog = finished_indices(&oplog).len().saturating_sub(1);

    // "unknown" callbacks come from AgentInvocationFinished entries whose
    // matching AgentInvocationStarted was in a prior batch sent to a
    // different plugin worker instance (e.g. after shard reassignment /
    // locality recovery). These are still valid add invocations; they
    // just couldn't be labelled.
    let effective_add_count = add_count + unknown_count;

    tracing::info!(
        "After {CRASH_ROUNDS} crash rounds: received {} invocations \
         ({add_count} adds, {unknown_count} unknown, {init_count} inits). \
         Oplog has {completed_adds_in_oplog} completed adds (expected {expected_total_adds}).",
        batches.invocation_count(),
    );

    // No duplicate oplog indices ever
    batches.assert_unique_oplog_indices();

    // All synchronous invocations must appear in the oplog
    assert_eq!(
        completed_adds_in_oplog, expected_total_adds,
        "All synchronous invocations must appear in the oplog"
    );

    // Every completed add must have exactly one callback delivery.
    // Some may be labelled "unknown" when a batch boundary splits
    // AgentInvocationStarted / AgentInvocationFinished and locality
    // recovery migrated to a new plugin worker in between.
    assert_eq!(
        effective_add_count, completed_adds_in_oplog,
        "Oplog processor must deliver exactly one callback per completed invocation. \
         Worker completed {completed_adds_in_oplog} adds but oplog processor delivered \
         {effective_add_count} callbacks ({add_count} add + {unknown_count} unknown)."
    );

    Ok(())
}

// ============================================================================
// E5: No duplicates after crash (documents desired exactly-once behavior)
// ============================================================================

/// How long the test waits after the delivery before it crashes the workers.
const PRE_CRASH_SETTLE: Duration = Duration::from_secs(10);

#[test]
#[tracing::instrument]
async fn oplog_processor_no_duplicates_after_crash(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let callbacks = OplogProcessorCallbacks::start().await?;
    let processor = OplogProcessorPlugin::register(&user, &env.id, "oplog-processor-1").await?;
    let component = counters_with_processor(&user, &env.id, &processor, &callbacks).await?;

    let repo_id = agent_key!("Repository", "worker1");
    let worker_id = user.start_agent(&component.id, repo_id.clone()).await?;
    add_items(&user, &component, &repo_id, &ITEMS).await?;

    // Phase 1: wait for the worker oplog to show all 4 completed invocations
    // (1 agent-initialization + 3 add calls).
    callbacks
        .wait_for_oplog_completions(&user, &worker_id, 4, CALLBACK_TIMEOUT)
        .await?;

    // Phase 2: wait for the oplog processor callbacks to arrive before crashing.
    callbacks.wait_for_invocations(4, CALLBACK_TIMEOUT).await?;
    tokio::time::sleep(PRE_CRASH_SETTLE).await;

    crash_and_recover(&user, &worker_id).await?;

    add_items(&user, &component, &repo_id, &[("G1003", "Another Item")]).await?;

    callbacks
        .wait_for_oplog_completions(&user, &worker_id, 5, CALLBACK_TIMEOUT)
        .await?;

    let batches = callbacks.wait_for_invocations(5, CALLBACK_TIMEOUT).await?;
    assert_eq!(
        batches.function_names(),
        INIT_AND_FOUR_ADDS,
        "Function names mismatch"
    );
    // With exactly-once semantics, there should be no duplicate oplog indices.
    // May fail with current best-effort delivery — documents desired behavior.
    batches.assert_unique_oplog_indices();

    Ok(())
}

// ============================================================================
// E6: Multiple plugins — independent tracking
// ============================================================================

#[test]
#[tracing::instrument]
async fn oplog_processor_multiple_plugins_independent(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let callbacks_a = OplogProcessorCallbacks::start().await?;
    let callbacks_b = OplogProcessorCallbacks::start().await?;

    // Both installations use the same registration and grant.
    let processor = OplogProcessorPlugin::register(&user, &env.id, "oplog-processor-a").await?;
    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .with_parametrized_plugin(
            "Repository",
            &processor.grant.id,
            0,
            callbacks_a.plugin_parameters(),
        )
        .with_parametrized_plugin(
            "Repository",
            &processor.grant.id,
            1,
            callbacks_b.plugin_parameters(),
        )
        .store()
        .await?;

    let repo_id = agent_key!("Repository", "worker1");
    let worker_id = user.start_agent(&component.id, repo_id.clone()).await?;
    add_items(&user, &component, &repo_id, &ITEMS).await?;

    // Phase 1: wait for the worker oplog to show all 4 completed invocations
    // (1 agent-initialization + 3 add calls)
    callbacks_a
        .wait_for_oplog_completions(&user, &worker_id, 4, CALLBACK_TIMEOUT)
        .await?;

    // Phase 2: wait for both plugin callback collectors under one shared deadline
    let (batches_a, batches_b) = OplogProcessorCallbacks::wait_for_invocations_of_both(
        &callbacks_a,
        &callbacks_b,
        4,
        CALLBACK_TIMEOUT,
    )
    .await?;
    assert_eq!(
        batches_a.function_names(),
        INIT_AND_THREE_ADDS,
        "Function names mismatch"
    );
    assert_eq!(
        batches_b.function_names(),
        INIT_AND_THREE_ADDS,
        "Function names mismatch"
    );
    batches_a.assert_unique_oplog_indices();
    batches_b.assert_unique_oplog_indices();

    assert_each_installation_has_its_own_target(&user, &worker_id).await?;

    // Phase 3: point the first installation at a new callback server.
    let callbacks_updated = OplogProcessorCallbacks::start().await?;
    let updated =
        update_first_installation_parameters(&user, &component, &worker_id, &callbacks_updated)
            .await?;
    add_items(&user, &updated, &repo_id, &[("G1003", "New revision")]).await?;

    let updated_batches = callbacks_updated
        .wait_for_invocations(1, CALLBACK_TIMEOUT)
        .await?;
    assert_eq!(
        updated_batches.function_names(),
        ["add"],
        "Function names mismatch"
    );
    let unchanged_batches = callbacks_b
        .wait_for_invocations(5, CALLBACK_TIMEOUT)
        .await?;
    assert_eq!(
        unchanged_batches.function_names(),
        INIT_AND_FOUR_ADDS,
        "Function names mismatch"
    );
    assert_eq!(
        callbacks_a.batches().function_names(),
        INIT_AND_THREE_ADDS,
        "Function names mismatch"
    );
    assert_eq!(find_plugin_workers(&user, &worker_id).await.len(), 2);

    Ok(())
}

/// The first checkpoint of each installation names `processor-0` and `processor-1`, with
/// different target agents.
async fn assert_each_installation_has_its_own_target(
    user: &TestUserContext<EnvBasedTestDependencies>,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<()> {
    let oplog = user.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    let mut first_checkpoints = Vec::new();
    let mut seen = HashSet::new();
    for entry in oplog {
        if let PublicOplogEntry::OplogProcessorCheckpoint(checkpoint) = entry.entry
            && seen.insert(checkpoint.plugin.installation_id)
        {
            first_checkpoints.push((
                checkpoint.plugin.installation_name,
                checkpoint.target_agent_id,
            ));
        }
    }
    assert_eq!(first_checkpoints.len(), 2);
    assert_eq!(first_checkpoints[0].0, "processor-0");
    assert_eq!(first_checkpoints[1].0, "processor-1");
    assert_ne!(first_checkpoints[0].1, first_checkpoints[1].1);
    Ok(())
}

/// Changes the parameters of `processor-0` to post to `callbacks`, checks that both
/// installations keep their names and IDs, and updates the agent to the new revision.
async fn update_first_installation_parameters(
    user: &TestUserContext<EnvBasedTestDependencies>,
    component: &ComponentDto,
    worker_id: &OwnedAgentId,
    callbacks: &OplogProcessorCallbacks,
) -> anyhow::Result<ComponentDto> {
    let updated = user
        .update_component_with(
            &component.id,
            component.revision,
            None,
            Some(repository_plugin_update(PluginInstallationAction::Update(
                PluginInstallationUpdate {
                    installation_name: "processor-0".to_string(),
                    refresh_component: false,
                    new_priority: None,
                    new_parameters: Some(callbacks.plugin_parameters()),
                },
            ))),
            Vec::new(),
        )
        .await?;
    let repository = AgentTypeName("Repository".to_string());
    let initial_plugins = &component.metadata.agent_type_provision_configs[&repository].plugins;
    let updated_plugins = &updated.metadata.agent_type_provision_configs[&repository].plugins;
    assert_eq!(initial_plugins.len(), 2);
    assert_eq!(updated_plugins.len(), 2);
    assert_ne!(
        initial_plugins[0].installation_id,
        initial_plugins[1].installation_id
    );
    for (initial, updated) in initial_plugins.iter().zip(updated_plugins) {
        assert_eq!(initial.installation_name, updated.installation_name);
        assert_eq!(initial.installation_id, updated.installation_id);
    }
    user.auto_update_worker(worker_id, updated.revision, false)
        .await?;
    user.wait_for_status(worker_id, AgentStatus::Idle, UPDATE_TIMEOUT)
        .await?;
    Ok(updated)
}

// ============================================================================
// E7: Partial plugin failure — working plugin still receives entries
// ============================================================================

#[test]
#[tracing::instrument]
async fn oplog_processor_partial_plugin_failure(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;

    // Plugin A: working callback
    let callbacks_a = OplogProcessorCallbacks::start().await?;
    let processor_a =
        OplogProcessorPlugin::register(&user, &env.id, "oplog-processor-good").await?;

    // Plugin B: unreachable callback URL — will fail fast on connection refused
    let processor_b = processor_a
        .register_another(&user, &env.id, "oplog-processor-bad")
        .await?;

    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .with_parametrized_plugin(
            "Repository",
            &processor_a.grant.id,
            0,
            callbacks_a.plugin_parameters(),
        )
        .with_parametrized_plugin(
            "Repository",
            &processor_b.grant.id,
            1,
            BTreeMap::from([(
                "callback-url".to_string(),
                serde_json::json!("http://127.0.0.1:1/fail").to_string(),
            )]),
        )
        .store()
        .await?;

    let repo_id = agent_key!("Repository", "worker1");
    let worker_id = user.start_agent(&component.id, repo_id.clone()).await?;
    add_items(&user, &component, &repo_id, &ITEMS).await?;

    // Plugin A must receive exactly the expected entries with no duplicates.
    // Current bug: re-buffer on partial failure (plugin B fails) causes plugin A
    // to receive duplicate entries.
    callbacks_a
        .wait_for_oplog_completions(&user, &worker_id, 4, CALLBACK_TIMEOUT)
        .await?;
    let batches_a = callbacks_a
        .wait_for_invocations(4, CALLBACK_TIMEOUT)
        .await?;
    assert_eq!(
        batches_a.function_names(),
        INIT_AND_THREE_ADDS,
        "Function names mismatch"
    );
    batches_a.assert_unique_oplog_indices();

    // Worker should still be running despite plugin B's failure
    let metadata = user.get_worker_metadata(&worker_id).await?;
    assert_ne!(
        metadata.status,
        AgentStatus::Failed,
        "Worker should not have failed due to plugin failure"
    );

    Ok(())
}

// ============================================================================
// E8: Plugin activation mid-stream
// ============================================================================

#[test]
#[tracing::instrument]
async fn oplog_processor_activation_mid_stream(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let callbacks = OplogProcessorCallbacks::start().await?;

    // Create component WITHOUT plugin
    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;

    let repo_id = agent_key!("Repository", "worker1");
    let worker_id = user.start_agent(&component.id, repo_id.clone()).await?;

    // Invoke twice BEFORE plugin is activated
    add_items(&user, &component, &repo_id, &ITEMS[..2]).await?;

    // Now register plugin and add it to the component
    let processor = OplogProcessorPlugin::register(&user, &env.id, "oplog-processor-1").await?;
    let latest = user.get_latest_component_revision(&component.id).await?;
    let updated_component = user
        .update_component_with(
            &component.id,
            latest.revision,
            None,
            Some(repository_plugin_update(PluginInstallationAction::Install(
                PluginInstallation {
                    installation_name: "processor".to_string(),
                    source: PluginInstallationSource::Grant(PluginGrantSource {
                        environment_plugin_grant_id: processor.grant.id,
                    }),
                    priority: PluginPriority(0),
                    parameters: callbacks.plugin_parameters(),
                },
            ))),
            Vec::new(),
        )
        .await?;

    user.auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    user.wait_for_status(&worker_id, AgentStatus::Idle, UPDATE_TIMEOUT)
        .await?;

    // Invoke twice AFTER plugin is activated
    add_items(
        &user,
        &updated_component,
        &repo_id,
        &[ITEMS[2], ("G1003", "Another Item")],
    )
    .await?;

    // Plugin should only receive post-activation entries, NOT the 2 pre-activation adds.
    // Total completed invocations in the user worker oplog are now:
    // 1 agent-initialization + 2 pre-activation adds + 2 post-activation adds.
    callbacks
        .wait_for_oplog_completions(&user, &worker_id, 5, CALLBACK_TIMEOUT)
        .await?;
    let batches = callbacks.wait_for_invocations(2, CALLBACK_TIMEOUT).await?;
    let fn_names = batches.function_names();
    assert_eq!(
        fn_names.iter().filter(|f| f.as_str() == "add").count(),
        2,
        "Expected exactly 2 post-activation add callbacks (no pre-activation leakage), got: {:?}",
        fn_names
    );
    batches.assert_unique_oplog_indices();

    Ok(())
}

// ============================================================================
// E9: Plugin deactivation — no delivery after uninstall
// ============================================================================

#[test]
#[tracing::instrument]
async fn oplog_processor_deactivation(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let callbacks = OplogProcessorCallbacks::start().await?;
    let processor = OplogProcessorPlugin::register(&user, &env.id, "oplog-processor-1").await?;
    let component = counters_with_processor(&user, &env.id, &processor, &callbacks).await?;

    let repo_id = agent_key!("Repository", "worker1");
    let worker_id = user.start_agent(&component.id, repo_id.clone()).await?;
    add_items(&user, &component, &repo_id, &ITEMS).await?;

    // Phase 1: wait for the worker oplog to show all 4 completed baseline invocations.
    callbacks
        .wait_for_oplog_completions(&user, &worker_id, 4, CALLBACK_TIMEOUT)
        .await?;

    // Phase 2: wait for the initial callbacks to arrive before uninstalling the plugin.
    let batches = callbacks.wait_for_invocations(4, CALLBACK_TIMEOUT).await?;
    assert_eq!(
        batches.function_names(),
        INIT_AND_THREE_ADDS,
        "Function names mismatch"
    );
    let pre_deactivation_count = batches.invocation_count();

    // Uninstall the plugin via component update
    let latest = user.get_latest_component_revision(&component.id).await?;
    let updated_component = user
        .update_component_with(
            &component.id,
            latest.revision,
            None,
            Some(repository_plugin_update(
                PluginInstallationAction::Uninstall(PluginUninstallation {
                    installation_name: "processor-0".to_string(),
                }),
            )),
            Vec::new(),
        )
        .await?;

    user.auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    user.wait_for_status(&worker_id, AgentStatus::Idle, UPDATE_TIMEOUT)
        .await?;

    // Invoke after deactivation
    add_items(
        &user,
        &updated_component,
        &repo_id,
        &[
            ("G1003", "Post-deactivation item 1"),
            ("G1004", "Post-deactivation item 2"),
        ],
    )
    .await?;

    // Wait and verify no new callbacks arrived
    tokio::time::sleep(NO_REDELIVERY_WINDOW).await;
    let final_count = callbacks.batches().invocation_count();
    assert_eq!(
        final_count, pre_deactivation_count,
        "No new callbacks should arrive after plugin deactivation, got {final_count} vs {pre_deactivation_count}"
    );

    Ok(())
}

// ============================================================================
// E10: Idle worker — timer flush delivers small batches
// ============================================================================

#[test]
#[tracing::instrument]
async fn oplog_processor_idle_worker_timer_flush(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let callbacks = OplogProcessorCallbacks::start().await?;
    let processor = OplogProcessorPlugin::register(&user, &env.id, "oplog-processor-1").await?;
    let component = counters_with_processor(&user, &env.id, &processor, &callbacks).await?;

    let repo_id = agent_key!("Repository", "worker1");
    let worker_id = user.start_agent(&component.id, repo_id.clone()).await?;

    // Just one invocation (+ init) — small batch, must be delivered by timer (5s)
    // not by commit-count threshold (MAX_COMMIT_COUNT=3).
    let t0 = tokio::time::Instant::now();
    add_items(&user, &component, &repo_id, &ITEMS[..1]).await?;
    let invoke_done = t0.elapsed();

    callbacks
        .wait_for_oplog_completions(&user, &worker_id, 2, CALLBACK_TIMEOUT)
        .await?;
    let batches = callbacks.wait_for_invocations(2, CALLBACK_TIMEOUT).await?;
    let callback_arrived = t0.elapsed();
    let fn_names = batches.function_names();
    assert!(fn_names.contains(&"agent-initialization".to_string()));
    assert!(fn_names.contains(&"add".to_string()));
    batches.assert_unique_oplog_indices();

    // If the timer flush is working, callbacks should arrive ~5s after invocation,
    // not immediately. Log the timing for observability.
    tracing::info!(
        "E10: invoke completed in {:?}, callbacks arrived in {:?} (timer should add ~5s)",
        invoke_done,
        callback_arrived,
    );

    Ok(())
}

// ============================================================================
// E11: Rapid invocations — no loss under burst
// ============================================================================

#[test]
#[tracing::instrument]
async fn oplog_processor_rapid_invocations(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let callbacks = OplogProcessorCallbacks::start().await?;
    let processor = OplogProcessorPlugin::register(&user, &env.id, "oplog-processor-1").await?;
    let component = counters_with_processor(&user, &env.id, &processor, &callbacks).await?;

    let repo_id = agent_key!("Repository", "worker1");
    let _worker_id = user.start_agent(&component.id, repo_id.clone()).await?;

    // Rapid-fire 50 parallel invocations to stress the oplog processor
    let n = 50usize;
    let component = Arc::new(component);
    let mut tasks = JoinSet::new();
    for i in 0..n {
        let user = user.clone();
        let component = component.clone();
        let repo_id = repo_id.clone();
        tasks.spawn(async move {
            user.invoke_and_await_agent(
                &component,
                &repo_id,
                "add",
                data_value!(format!("G{i}"), format!("Item {i}")),
            )
            .await
        });
    }
    while let Some(r) = tasks.join_next().await {
        r.unwrap()?;
    }

    // init + n adds
    let batches = callbacks
        .wait_for_invocations(1 + n, CALLBACK_TIMEOUT)
        .await?;

    let fn_names = batches.function_names();
    assert!(
        fn_names
            .iter()
            .filter(|f| f.as_str() == "agent-initialization")
            .count()
            >= 1,
        "Expected at least one agent-initialization callback"
    );
    assert_eq!(
        fn_names.iter().filter(|f| f.as_str() == "add").count(),
        n,
        "Expected exactly {n} add callbacks"
    );
    batches.assert_unique_oplog_indices();

    Ok(())
}

// ============================================================================
// E12: No resend after confirmed delivery
// ============================================================================

/// How long the test waits after the delivery, so the flush and any confirmation are done
/// before the crash.
const FLUSH_SETTLE: Duration = Duration::from_secs(5);

#[test]
#[tracing::instrument]
async fn oplog_processor_no_resend_after_confirmed(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let callbacks = OplogProcessorCallbacks::start().await?;
    let processor = OplogProcessorPlugin::register(&user, &env.id, "oplog-processor-1").await?;
    let component = counters_with_processor(&user, &env.id, &processor, &callbacks).await?;

    let repo_id = agent_key!("Repository", "worker1");
    let worker_id = user.start_agent(&component.id, repo_id.clone()).await?;
    add_items(&user, &component, &repo_id, &ITEMS).await?;

    // Phase 1: wait for the worker oplog to show all 4 completed invocations
    // (1 agent-initialization + 3 add calls).
    // This is only a readiness/diagnostic step; callback receipt remains the
    // semantic pre-crash gate.
    callbacks
        .wait_for_oplog_completions(&user, &worker_id, 4, CALLBACK_TIMEOUT)
        .await?;

    // Phase 2: wait for the oplog processor callbacks to arrive — this is the
    // real pre-crash confirmation gate (confirmed external delivery).
    callbacks.wait_for_invocations(4, CALLBACK_TIMEOUT).await?;
    tokio::time::sleep(FLUSH_SETTLE).await;

    crash_and_recover(&user, &worker_id).await?;

    // Wait to see if any resends happen
    tokio::time::sleep(NO_REDELIVERY_WINDOW).await;
    let final_count = callbacks.batches().invocation_count();

    // With exactly-once semantics (checkpoint-based confirmation), count must remain 4.
    // Current bug: no checkpoint, so crash recovery re-delivers already-confirmed entries.
    assert_eq!(
        final_count, 4,
        "No resend after confirmed delivery — got {final_count} invocations instead of 4"
    );

    Ok(())
}

// ============================================================================
// A guest's oplog read and the parameters of a plugin installation
// ============================================================================

/// The byte strings in the JSON form of a typed value: lists of `u8` values and binary payloads.
fn byte_strings(value: &serde_json::Value, out: &mut Vec<Vec<u8>>) {
    match value {
        serde_json::Value::Array(items) => {
            let as_u8 = |item: &serde_json::Value| {
                let number = match item {
                    serde_json::Value::Object(map) if map.get("kind") == Some(&"u8".into()) => {
                        map.get("value")
                    }
                    other => Some(other),
                };
                number
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|n| u8::try_from(n).ok())
            };
            match items.iter().map(as_u8).collect::<Option<Vec<u8>>>() {
                Some(bytes) if !bytes.is_empty() => out.push(bytes),
                _ => items.iter().for_each(|item| byte_strings(item, out)),
            }
        }
        serde_json::Value::Object(map) => map.values().for_each(|item| byte_strings(item, out)),
        _ => {}
    }
}

/// The byte strings that the host-call responses of an oplog hold, such as the chunks that a
/// guest's oplog reads recorded.
fn recorded_response_bytes(oplog: &[PublicOplogEntryWithIndex]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for entry in oplog {
        if let PublicOplogEntry::End(end) = &entry.entry
            && let Some(response) = &end.response
        {
            byte_strings(&serde_json::to_value(response.value()).unwrap(), &mut out);
        }
    }
    out
}

/// The chunks that the guest's oplog reads recorded, as text.
fn recorded_chunks(oplog: &[PublicOplogEntryWithIndex]) -> Vec<String> {
    recorded_response_bytes(oplog)
        .into_iter()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .collect()
}

/// A REST oplog read shows the parameters of a plugin installation. The guest's own oplog keeps
/// a copy of every chunk that the guest reads with `get-oplog` and `search-oplog`, and these
/// chunks show the installation without its parameters. A replay after an executor restart
/// returns the recorded chunks, and a new read after it also shows no parameters.
#[test]
#[tracing::instrument]
async fn a_guest_oplog_read_records_no_installation_parameters(
    deps: &EnvBasedTestDependencies,
    cluster_control: &WorkerExecutorClusterControlStub,
) -> anyhow::Result<()> {
    const PLUGIN_NAME: &str = "oplog-processor-guest-read";
    const MARKER: &str = "parametermarker5c1d";

    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let callbacks = OplogProcessorCallbacks::start().await?;
    let processor = OplogProcessorPlugin::register(&user, &env.id, PLUGIN_NAME).await?;

    let mut parameters = callbacks.plugin_parameters();
    let settings = serde_json::json!({"batchLimit": 7, "labels": [MARKER]}).to_string();
    parameters.insert("settings".to_string(), settings.clone());
    let component = user
        .component(&env.id, "golem_it_host_api_tests_release")
        .name("golem-it:host-api-tests")
        .with_parametrized_plugin("GolemHostApi", &processor.grant.id, 0, parameters)
        .store()
        .await?;
    let agent_id = agent_key!("GolemHostApi", "guest-oplog-read");
    let worker_id = user.start_agent(&component.id, agent_id.clone()).await?;

    let read_own_oplog = async || -> anyhow::Result<Result<(), String>> {
        user.invoke_and_await_agent(
            &component,
            &agent_id,
            "read_own_oplog_result",
            data_value!(),
        )
        .await?
        .into_typed()
    };
    assert_eq!(read_own_oplog().await?, Ok(()));
    assert_eq!(
        user.invoke_and_await_agent(
            &component,
            &agent_id,
            "search_own_oplog_result",
            data_value!("create"),
        )
        .await?
        .into_typed::<Result<(), String>>()?,
        Ok(())
    );

    // A REST read shows the installation with its parameters.
    let oplog = user.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let PublicOplogEntry::Create(create) = &oplog[0].entry else {
        panic!("the first entry is not Create: {:?}", oplog[0].entry);
    };
    assert!(
        create.initial_active_plugins.iter().any(|plugin| {
            plugin.plugin_name == PLUGIN_NAME
                && plugin.parameters.get("settings") == Some(&settings)
        }),
        "{create:?}"
    );

    // Both recorded chunks show the installation, and neither shows its parameters.
    let chunks = recorded_chunks(&oplog);
    let with_installation = chunks
        .iter()
        .filter(|chunk| chunk.contains(PLUGIN_NAME))
        .count();
    assert!(with_installation >= 2, "{chunks:?}");
    for chunk in &chunks {
        assert!(!chunk.contains(MARKER), "a recorded chunk: {chunk}");
    }

    // The agent is reconstructed from its oplog and reads it again.
    kill_executors(cluster_control).await?;
    cluster_control.restart_all().await;
    user.wait_for_statuses(
        &worker_id,
        &[AgentStatus::Idle, AgentStatus::Running],
        RECOVERY_TIMEOUT,
    )
    .await?;
    assert_eq!(read_own_oplog().await?, Ok(()));

    let chunks = recorded_chunks(&user.get_oplog(&worker_id, OplogIndex::INITIAL).await?);
    let with_installation_after_restart = chunks
        .iter()
        .filter(|chunk| chunk.contains(PLUGIN_NAME))
        .count();
    assert!(
        with_installation_after_restart > with_installation,
        "{chunks:?}"
    );
    for chunk in &chunks {
        assert!(!chunk.contains(MARKER), "a recorded chunk: {chunk}");
    }

    Ok(())
}

/// The processor installations of the agent type of a component, in list order.
fn processor_installations(
    component: &ComponentDto,
    agent_type: &str,
) -> Vec<golem_common::model::component::InstalledPlugin> {
    component.metadata.agent_type_provision_configs[&AgentTypeName(agent_type.to_string())]
        .plugins
        .clone()
}

#[test]
#[tracing::instrument]
async fn oplog_processor_installed_from_environment_component_in_list_order(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;

    let audit_callbacks = OplogProcessorCallbacks::start().await?;
    let metrics_callbacks = OplogProcessorCallbacks::start().await?;

    let processor = user
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;

    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .with_processor_component(
            "Repository",
            "audit",
            &processor.component_name,
            0,
            audit_callbacks.plugin_parameters(),
        )
        .with_processor_component(
            "Repository",
            "metrics",
            &processor.component_name,
            1,
            metrics_callbacks.plugin_parameters(),
        )
        .store()
        .await?;

    let installations = processor_installations(&component, "Repository");
    assert_eq!(
        installations
            .iter()
            .map(|i| (i.installation_name.as_str(), i.priority))
            .collect::<Vec<_>>(),
        [("audit", PluginPriority(0)), ("metrics", PluginPriority(1))]
    );
    assert_ne!(
        installations[0].installation_id,
        installations[1].installation_id
    );
    for installation in &installations {
        assert_eq!(installation.environment_plugin_grant_id, None);
        assert_eq!(installation.plugin_name, processor.component_name.0);
        assert_eq!(
            installation.oplog_processor_component_id,
            Some(processor.id)
        );
        assert_eq!(
            installation.oplog_processor_component_revision,
            Some(processor.revision)
        );
    }

    let repo_id = agent_key!("Repository", "worker1");
    let worker_id = user.start_agent(&component.id, repo_id.clone()).await?;
    for (sku, name) in [("G1000", "Golem T-Shirt M"), ("G1001", "Mud Golem")] {
        user.invoke_and_await_agent(&component, &repo_id, "add", data_value!(sku, name))
            .await?;
    }
    audit_callbacks
        .wait_for_oplog_completions(&user, &worker_id, 3, CALLBACK_TIMEOUT)
        .await?;
    let (audit, metrics) = OplogProcessorCallbacks::wait_for_invocations_of_both(
        &audit_callbacks,
        &metrics_callbacks,
        3,
        CALLBACK_TIMEOUT,
    )
    .await?;
    let expected = ["agent-initialization", "add", "add"];
    assert_eq!(audit.function_names(), expected);
    assert_eq!(metrics.function_names(), expected);

    let mut first_checkpoints = Vec::new();
    let mut seen = HashSet::new();
    for entry in user.get_oplog(&worker_id, OplogIndex::INITIAL).await? {
        if let PublicOplogEntry::OplogProcessorCheckpoint(checkpoint) = entry.entry
            && seen.insert(checkpoint.plugin.installation_id)
        {
            first_checkpoints.push(checkpoint.plugin.installation_name);
        }
    }
    assert_eq!(first_checkpoints, ["audit", "metrics"]);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn deactivating_a_processor_stops_delivery_for_one_agent_only(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let client = user
        .deps
        .worker_service()
        .worker_http_client(&user.token)
        .await;

    let callbacks = OplogProcessorCallbacks::start().await?;

    let processor = user
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;
    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .with_processor_component(
            "Repository",
            "audit",
            &processor.component_name,
            0,
            callbacks.plugin_parameters(),
        )
        .store()
        .await?;

    let stopped_key = agent_key!("Repository", "stopped");
    let running_key = agent_key!("Repository", "running");
    let stopped = user.start_agent(&component.id, stopped_key.clone()).await?;
    let running = user.start_agent(&component.id, running_key.clone()).await?;
    let add = |key, sku: &'static str| {
        let user = &user;
        let component = &component;
        async move {
            user.invoke_and_await_agent(component, key, "add", data_value!(sku, "Item"))
                .await
        }
    };
    let delivered_of =
        |agent: &OwnedAgentId| callbacks.batches().from_source(&agent.agent_id.to_string());
    let wait_for_agent = |agent: &OwnedAgentId, count: usize| {
        let agent = agent.clone();
        let callbacks = &callbacks;
        async move {
            let source = agent.agent_id.to_string();
            let start = tokio::time::Instant::now();
            while callbacks.batches().from_source(&source).invocation_count() < count {
                assert!(
                    start.elapsed() < CALLBACK_TIMEOUT,
                    "timed out waiting for {count} delivered invocations of {source}"
                );
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    };

    add(&stopped_key, "G1").await?;
    add(&running_key, "G1").await?;
    // Each agent: agent-initialization and one add.
    wait_for_agent(&stopped, 2).await;
    wait_for_agent(&running, 2).await;

    client
        .deactivate_plugin(&env.id.0, &stopped.agent_id.0, 0, None)
        .await?;

    add(&stopped_key, "G2").await?;
    add(&running_key, "G2").await?;
    wait_for_agent(&running, 3).await;
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(
        delivered_of(&stopped).invocation_count(),
        2,
        "a deactivated processor receives nothing for its agent"
    );
    assert_eq!(delivered_of(&running).invocation_count(), 3);

    client
        .activate_plugin(&env.id.0, &stopped.agent_id.0, 0, None)
        .await?;
    add(&stopped_key, "G3").await?;
    add(&running_key, "G3").await?;
    wait_for_agent(&stopped, 3).await;
    wait_for_agent(&running, 4).await;
    let delivered = delivered_of(&stopped);
    delivered.assert_unique_oplog_indices();
    assert_eq!(
        delivered_of(&running).function_names(),
        ["agent-initialization", "add", "add", "add"],
        "the other agent keeps receiving before, during and after the interval"
    );

    // The agent's oplog places the entries of the three adds before, during and after the
    // inactive interval, which the deactivation and the activation entries bound.
    let oplog = user.get_oplog(&stopped, OplogIndex::INITIAL).await?;
    let index_of = |wanted: &dyn Fn(&PublicOplogEntry) -> bool| {
        oplog
            .iter()
            .find(|entry| wanted(&entry.entry))
            .map(|entry| entry.oplog_index.as_u64())
            .expect("the oplog has the entry")
    };
    let deactivated_at = index_of(&|e| matches!(e, PublicOplogEntry::DeactivatePlugin(_)));
    let activated_at = index_of(&|e| matches!(e, PublicOplogEntry::ActivatePlugin(_)));
    assert!(deactivated_at < activated_at);
    // Both entries name the user who sent the request, in both roles.
    for entry in &oplog {
        let requester = match &entry.entry {
            PublicOplogEntry::DeactivatePlugin(params) => &params.requester,
            PublicOplogEntry::ActivatePlugin(params) => &params.requester,
            _ => continue,
        };
        assert!(
            matches!(&requester.original,
                golem_common::model::caller::PublicPrincipal::Account(account)
                    if account.account_id == user.account_id),
            "{requester:?}"
        );
        assert_eq!(requester.immediate, requester.original);
    }
    let finished_during = oplog
        .iter()
        .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .filter(|entry| (deactivated_at..activated_at).contains(&entry.oplog_index.as_u64()))
        .count();
    assert_eq!(
        finished_during, 1,
        "one add ran while the processor was inactive"
    );

    let mut before = Vec::new();
    let mut during = Vec::new();
    let mut after = Vec::new();
    for batch in delivered.iter() {
        for invocation in &batch.invocations {
            let bucket = if invocation.oplog_index < deactivated_at {
                &mut before
            } else if invocation.oplog_index < activated_at {
                &mut during
            } else {
                &mut after
            };
            bucket.push(invocation.fn_name.as_str());
        }
    }
    assert_eq!(before, ["agent-initialization", "add"]);
    assert!(
        during.is_empty(),
        "the inactive interval is not backfilled, got {during:?}"
    );
    assert_eq!(after, ["add"], "delivery resumes after the activation");

    Ok(())
}
