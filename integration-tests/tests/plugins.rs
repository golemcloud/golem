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
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use bytes::Bytes;
use golem_client::api::{RegistryServiceClient, WorkerClient};
use golem_common::model::agent::{AgentMode, AgentTypeName, OwnedAgentId, OwnerKind};
use golem_common::model::base64::Base64;
use golem_common::model::component::{
    AgentTypeProvisionConfigUpdate, ComponentProvisionConfigCreation, ComponentUpdate,
    PluginGrantSource, PluginInstallation, PluginInstallationAction, PluginInstallationSource,
    PluginInstallationUpdate, PluginPriority, PluginUninstallation, ToolDeploymentConfigUpdate,
    ToolProvisionConfigUpdate,
};
use golem_common::model::environment_plugin_grant::EnvironmentPluginGrantCreation;
use golem_common::model::oplog::{PublicOplogEntry, PublicOplogEntryWithIndex};
use golem_common::model::permission_share::{
    PermissionShareCreation, PermissionShareData, PermissionShareName,
};
use golem_common::model::plugin_registration::{
    OplogProcessorPluginSpec, PluginRegistrationCreation, PluginSpecDto,
};
use golem_common::model::tool::ToolBindingInput;
use golem_common::model::tool_middleware::ToolMiddlewareInstallation;
use golem_common::model::{AgentStatus, OplogIndex};
use golem_common::schema::{ExternalTypedSchemaValue, IntoSchema, IntoTypedSchemaValue};
use golem_common::{agent_key, data_value};
use golem_test_framework::config::{
    EnvBasedTestDependencies, TestDependencies, WorkerExecutorClusterControl,
    WorkerExecutorClusterControlStub,
};
use golem_test_framework::dsl::{
    TestDsl, TestDslExtended, default_test_agent_initial_permissions_for_account,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use test_r::{inherit_test_dep, test};
use tokio::task::{JoinHandle, JoinSet};
use tracing::Instrument;

inherit_test_dep!(EnvBasedTestDependencies);
inherit_test_dep!(WorkerExecutorClusterControlStub);

const STANDALONE_PROCESSOR_CALLBACK_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(IntoSchema)]
struct StandaloneProcessorInput {
    value: String,
}

// ============================================================================
// Helpers
// ============================================================================

/// Per-batch delivery record from the oplog processor test component.
#[derive(Clone, Debug, serde::Deserialize)]
struct BatchCallback {
    #[allow(dead_code)]
    source_worker_id: String,
    #[allow(dead_code)]
    account_id: String,
    #[allow(dead_code)]
    agent_type: Option<String>,
    first_entry_index: u64,
    entry_count: u64,
    invocations: Vec<InvocationRecord>,
    /// Enriched durable host-call entries (Start/End/Cancelled) observed by the
    /// plugin after calling `enrich-oplog-entries` on the batch
    #[serde(default)]
    durable_entries: Vec<DurableEntryRecord>,
    /// The caller that the processor guest observes for this batch
    caller: CallerRecord,
}

#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
struct CallerRecord {
    original: PrincipalRecord,
    immediate: PrincipalRecord,
}

#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
struct PrincipalRecord {
    kind: String,
    account_id: Option<String>,
    agent_id: Option<String>,
}

#[derive(Clone, Debug, serde::Deserialize)]
struct InvocationRecord {
    oplog_index: u64,
    fn_name: String,
    /// The principal that started the chain, when the start was in the same batch
    #[serde(default)]
    original_caller: Option<CallerRoleRecord>,
    /// The principal that made the call, when the start was in the same batch
    #[serde(default)]
    immediate_caller: Option<CallerRoleRecord>,
}

/// One role of an invocation's caller, as the oplog processor saw it.
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
struct CallerRoleRecord {
    kind: String,
    subject: Option<String>,
}

/// Post-enrichment evidence of a durable host-call entry, as observed by the
/// oplog processor plugin guest.
#[derive(Clone, Debug, serde::Deserialize)]
struct DurableEntryRecord {
    oplog_index: u64,
    /// "start", "end" or "cancelled"
    kind: String,
    /// The durable function name (present for `start` entries)
    function_name: Option<String>,
    /// The oplog index of the matching `start` entry (present for `end` and
    /// `cancelled` entries)
    start_index: Option<u64>,
    /// Whether the entry carried a typed-schema-value payload
    has_payload: bool,
}

/// Extract function names from batches, sorted by oplog_index.
fn extract_function_names(batches: &[BatchCallback]) -> Vec<String> {
    let mut all: Vec<_> = batches.iter().flat_map(|b| b.invocations.iter()).collect();
    all.sort_by_key(|i| i.oplog_index);
    all.into_iter().map(|i| i.fn_name.clone()).collect()
}

/// Assert that all invocation oplog indices across batches are unique (no duplicate deliveries).
fn assert_unique_oplog_indices(batches: &[BatchCallback]) {
    let indices: Vec<u64> = batches
        .iter()
        .flat_map(|b| b.invocations.iter().map(|i| i.oplog_index))
        .collect();
    let unique: HashSet<u64> = indices.iter().copied().collect();
    assert_eq!(
        indices.len(),
        unique.len(),
        "Duplicate oplog indices found: {:?}",
        indices
    );
}

/// Assert that the function names match the expected list, sorted by oplog_index.
fn assert_function_names(batches: &[BatchCallback], expected_fns: &[&str]) {
    let actual_fns = extract_function_names(batches);
    let expected: Vec<String> = expected_fns.iter().map(|s| s.to_string()).collect();
    assert_eq!(actual_fns, expected, "Function names mismatch");
}

/// Count total invocations across all batches.
fn invocation_count(batches: &[BatchCallback]) -> usize {
    batches.iter().map(|b| b.invocations.len()).sum()
}

/// Assert that batch entry ranges don't overlap (no duplicate entry delivery).
#[allow(dead_code)]
fn assert_no_overlapping_batches(batches: &[BatchCallback]) {
    let mut ranges: Vec<(u64, u64)> = batches
        .iter()
        .map(|b| (b.first_entry_index, b.first_entry_index + b.entry_count - 1))
        .collect();
    ranges.sort_by_key(|r| r.0);
    for pair in ranges.windows(2) {
        assert!(
            pair[0].1 < pair[1].0,
            "Overlapping batch ranges: {:?} and {:?}",
            pair[0],
            pair[1]
        );
    }
}

/// Starts an HTTP callback server and returns (callback_url, received_batches, server_handle).
async fn start_callback_server() -> (String, Arc<Mutex<Vec<BatchCallback>>>, JoinHandle<()>) {
    let received_batches: Arc<Mutex<Vec<BatchCallback>>> = Arc::new(Mutex::new(Vec::new()));
    let received_clone = received_batches.clone();

    // Keep the listener address family aligned with the callback URL. Using
    // `localhost` against an IPv4-only listener flakes in CI when the client
    // resolves it to IPv6.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host_http_port = listener.local_addr().unwrap().port();

    let http_server = tokio::spawn(async move {
        let route = Router::new().route(
            "/callback",
            post(move |body: Bytes| {
                async move {
                    let body_str = String::from_utf8(body.to_vec()).unwrap();
                    let batch: BatchCallback = serde_json::from_str(&body_str).unwrap();
                    let mut batches = received_clone.lock().unwrap();
                    batches.push(batch);
                    "ok"
                }
                .in_current_span()
            }),
        );

        axum::serve(listener, route).await.unwrap();
    });

    let callback_url = format!("http://127.0.0.1:{host_http_port}/callback");
    (callback_url, received_batches, http_server)
}

/// Starts an HTTP callback server that can be gated — when `enabled` is false it returns 503.
/// Returns (callback_url, received_batches, enabled_flag, server_handle).
#[allow(dead_code)]
async fn start_callback_server_gated() -> (
    String,
    Arc<Mutex<Vec<BatchCallback>>>,
    Arc<AtomicBool>,
    JoinHandle<()>,
) {
    let received_batches: Arc<Mutex<Vec<BatchCallback>>> = Arc::new(Mutex::new(Vec::new()));
    let received_clone = received_batches.clone();
    let enabled = Arc::new(AtomicBool::new(false));
    let enabled_clone = enabled.clone();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host_http_port = listener.local_addr().unwrap().port();

    let http_server = tokio::spawn(async move {
        let route = Router::new().route(
            "/callback",
            post(move |body: Bytes| {
                let received = received_clone.clone();
                let enabled = enabled_clone.clone();
                async move {
                    if !enabled.load(Ordering::Relaxed) {
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    let body_str = String::from_utf8(body.to_vec()).unwrap();
                    let batch: BatchCallback = serde_json::from_str(&body_str).unwrap();
                    let mut batches = received.lock().unwrap();
                    batches.push(batch);
                    "ok".into_response()
                }
                .in_current_span()
            }),
        );

        axum::serve(listener, route).await.unwrap();
    });

    let callback_url = format!("http://127.0.0.1:{host_http_port}/callback");
    (callback_url, received_batches, enabled, http_server)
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

/// Waits for at least `expected_count` invocations from **both** callback collectors
/// under one shared deadline. Returns (batches_a, batches_b). Panics on timeout with
/// per-plugin diagnostic counts.
async fn wait_for_invocations_both(
    received_a: &Arc<Mutex<Vec<BatchCallback>>>,
    received_b: &Arc<Mutex<Vec<BatchCallback>>>,
    expected_count: usize,
    timeout: Duration,
) -> (Vec<BatchCallback>, Vec<BatchCallback>) {
    let start = tokio::time::Instant::now();
    loop {
        let batches_a = received_a.lock().unwrap().clone();
        let batches_b = received_b.lock().unwrap().clone();
        let count_a = invocation_count(&batches_a);
        let count_b = invocation_count(&batches_b);
        if count_a >= expected_count && count_b >= expected_count {
            return (batches_a, batches_b);
        }
        if start.elapsed() > timeout {
            panic!(
                "Timed out waiting for oplog processor callbacks \
                 (plugin A: {} of {} invocations across {} batches: {:?}; \
                  plugin B: {} of {} invocations across {} batches: {:?})",
                count_a,
                expected_count,
                batches_a.len(),
                batches_a,
                count_b,
                expected_count,
                batches_b.len(),
                batches_b,
            );
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Waits for at least `expected_count` invocations (across batches) within `timeout`.
/// Returns the collected batches. Panics on timeout.
async fn wait_for_invocations(
    received: &Arc<Mutex<Vec<BatchCallback>>>,
    expected_count: usize,
    timeout: Duration,
) -> Vec<BatchCallback> {
    let start = tokio::time::Instant::now();
    loop {
        let batches = received.lock().unwrap().clone();
        let count = invocation_count(&batches);
        if count >= expected_count {
            return batches;
        }
        if start.elapsed() > timeout {
            panic!(
                "Timed out waiting for oplog processor callbacks (got {} of {} expected invocations, {} batches: {:?})",
                count,
                expected_count,
                batches.len(),
                batches,
            );
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Waits for at least `expected_count` completed invocations (`AgentInvocationFinished` entries)
/// in the worker's oplog. On timeout, prints both the oplog completion count and the current
/// callback count for diagnostics.
async fn wait_for_oplog_completions(
    user: &(impl TestDsl + Send + Sync + ?Sized),
    worker_id: &OwnedAgentId,
    expected_count: usize,
    timeout: Duration,
    received: &Arc<Mutex<Vec<BatchCallback>>>,
) {
    let start = tokio::time::Instant::now();
    loop {
        let oplog = user
            .get_oplog(worker_id, OplogIndex::INITIAL)
            .await
            .unwrap_or_default();

        let completed = oplog
            .iter()
            .filter(|e| matches!(&e.entry, PublicOplogEntry::AgentInvocationFinished(_)))
            .count();

        if completed >= expected_count {
            return;
        }

        if start.elapsed() > timeout {
            let batches = received.lock().unwrap().clone();
            panic!(
                "Timed out waiting for oplog completions \
                 (got {} of {} expected AgentInvocationFinished entries; \
                 {} callback invocations across {} batches: {:?})",
                completed,
                expected_count,
                invocation_count(&batches),
                batches.len(),
                batches,
            );
        }

        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

// ============================================================================
// E1 + E2: Basic delivery + oplog verification
// ============================================================================

#[test]
#[tracing::instrument]
async fn oplog_processor(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let client = user.registry_service_client().await;
    let (_, env) = user.app_and_env().await?;

    let (callback_url, received_batches, _http_server) = start_callback_server().await;

    let plugin_component = user
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;

    let oplog_processor_plugin = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "oplog-processor-1".to_string(),
                version: "v1".to_string(),
                description: "A test".to_string(),
                icon: Base64(Vec::new()),
                homepage: "none".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: plugin_component.id,
                    component_revision: plugin_component.revision,
                }),
            },
        )
        .await?;

    let oplog_processor_plugin_grant = client
        .create_environment_plugin_grant(
            &env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: oplog_processor_plugin.id,
            },
        )
        .await?;

    let mut plugin_params = BTreeMap::new();
    plugin_params.insert("callback-url".to_string(), callback_url.clone());

    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .with_parametrized_plugin(
            "Repository",
            &oplog_processor_plugin_grant.id,
            0,
            plugin_params,
        )
        .store()
        .await?;

    let repo_id = agent_key!("Repository", "worker1");
    let worker_id = user.start_agent(&component.id, repo_id.clone()).await?;

    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1000", "Golem T-Shirt M"),
    )
    .await?;

    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1001", "Golem Cloud Subscription 1y"),
    )
    .await?;

    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1002", "Mud Golem"),
    )
    .await?;

    // Phase 1: wait for the worker oplog to show all 4 completed invocations
    // (1 agent-initialization + 3 add calls).
    //
    // This is the first oplog-processor test to run in the group, so it pays the
    // cold compilation cost of both the agent component and the oplog-processor
    // plugin component. Plugin components embed the large wit-bindgen generated
    // `oplog-entry` lifting code, whose cold compile time is high enough to
    // exceed the default 120s waits; the budgets here are raised accordingly.
    wait_for_oplog_completions(
        &user,
        &worker_id,
        4,
        Duration::from_secs(300),
        &received_batches,
    )
    .await;

    // E1: Wait for callbacks and verify function names + unique oplog indices
    let batches = wait_for_invocations(&received_batches, 4, Duration::from_secs(300)).await;
    assert_function_names(&batches, &["agent-initialization", "add", "add", "add"]);
    assert_unique_oplog_indices(&batches);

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

    // The first dispatch resolves a local target through the real per-executor plugin service.
    // Its persisted identity must be the processor owner, not an untyped component agent.
    let targets = find_plugin_workers(&user, &worker_id).await;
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
                if matches!(parameters.invocation,
                    golem_common::model::oplog::PublicAgentInvocation::ProcessOplogEntries(_))
        )));
        assert!(
            !target_oplog.iter().any(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationStarted(parameters)
                    if matches!(parameters.invocation,
                        golem_common::model::oplog::PublicAgentInvocation::AgentInitialization(_))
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
    let installer_client = installer.registry_service_client().await;

    let environment = format!(
        "{}/{}/{}",
        owner.account_email.as_str(),
        env.application_name.0,
        env.name.0
    );
    let grantee = installer.account_email.as_str();
    owner
        .registry_service_client()
        .await
        .create_permission_share(
            &owner.account_id.0,
            &PermissionShareCreation {
                target_account_email: installer.account_email.clone(),
                name: PermissionShareName("plugin-installer-access".to_string()),
                data: PermissionShareData {
                    lower_positive: vec![
                        format!("environment({environment}) @ {grantee} : view :"),
                        format!("environment({environment}) @ {grantee} : view-deployment-plan :"),
                        format!("environment({environment}) @ {grantee} : deploy :"),
                        format!("component({environment}/*) @ {grantee} : create : *"),
                        format!("component({environment}/*) @ {grantee} : view : *"),
                        format!("component({environment}/*) @ {grantee} : update : *"),
                        format!("environment.plugin-grant({environment}) @ {grantee} : create : *"),
                        format!("environment.plugin-grant({environment}) @ {grantee} : view : *"),
                    ],
                    lower_negative: Vec::new(),
                    upper_positive: Vec::new(),
                    upper_negative: Vec::new(),
                },
            },
        )
        .await?;

    let (callback_url, received_batches, _http_server) = start_callback_server().await;

    let plugin_component = installer
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;
    let oplog_processor_plugin = installer_client
        .create_plugin(
            &installer.account_id.0,
            &PluginRegistrationCreation {
                name: "oplog-processor-caller".to_string(),
                version: "v1".to_string(),
                description: "A test".to_string(),
                icon: Base64(Vec::new()),
                homepage: "none".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: plugin_component.id,
                    component_revision: plugin_component.revision,
                }),
            },
        )
        .await?;
    let oplog_processor_plugin_grant = installer_client
        .create_environment_plugin_grant(
            &env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: oplog_processor_plugin.id,
            },
        )
        .await?;

    let mut plugin_params = BTreeMap::new();
    plugin_params.insert("callback-url".to_string(), callback_url.clone());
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
            Some(BTreeMap::from([(
                AgentTypeName("Repository".to_string()),
                AgentTypeProvisionConfigUpdate {
                    plugin_updates: vec![PluginInstallationAction::Install(PluginInstallation {
                        installation_name: "processor".to_string(),
                        source: PluginInstallationSource::Grant(PluginGrantSource {
                            environment_plugin_grant_id: oplog_processor_plugin_grant.id,
                        }),
                        priority: PluginPriority(0),
                        parameters: plugin_params,
                    })],
                    ..Default::default()
                },
            )])),
            Vec::new(),
        )
        .await?;

    let component = if owner_updates_the_installation {
        let updated = owner
            .update_component_with(
                &component.id,
                component.revision,
                None,
                Some(BTreeMap::from([(
                    AgentTypeName("Repository".to_string()),
                    AgentTypeProvisionConfigUpdate {
                        plugin_updates: vec![PluginInstallationAction::Update(
                            PluginInstallationUpdate {
                                installation_name: "processor".to_string(),
                                refresh_component: false,
                                new_priority: Some(PluginPriority(1)),
                                new_parameters: Some(BTreeMap::from([
                                    ("callback-url".to_string(), callback_url.clone()),
                                    ("updated".to_string(), "yes".to_string()),
                                ])),
                            },
                        )],
                        ..Default::default()
                    },
                )])),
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
            plugins[0].parameters.get("updated").map(String::as_str),
            Some("yes")
        );
        assert_eq!(plugins[0].installed_by, installer.account_id);
        updated
    } else {
        component
    };

    let repo_id = agent_key!("Repository", "installer-caller");
    let worker_id = owner.start_agent(&component.id, repo_id.clone()).await?;
    owner
        .invoke_and_await_agent(
            &component,
            &repo_id,
            "add",
            data_value!("G1000", "Golem T-Shirt M"),
        )
        .await?;

    let batches = wait_for_invocations(&received_batches, 2, Duration::from_secs(300)).await;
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
    for batch in &batches {
        assert_eq!(batch.source_worker_id, worker_id.agent_id.to_string());
        assert_eq!(batch.caller, expected);
    }

    Ok(())
}

// ============================================================================
// P3 host-call entries: delivery + enrichment of Start/End/Cancelled + payloads
// ============================================================================

/// The source worker performs P3 HTTP calls (POST with a streamed request body and
/// GET with a streamed body read), producing concurrent-durability `Start`/`End`
/// oplog entries with `typed-schema-value` payloads; a second worker cancels a
/// pending non-idempotent POST mid-flight, producing a durable-call `Cancelled`
/// entry. The oplog processor plugin receives these entries and calls the host's
/// `enrich-oplog-entries` on every batch (unwrapping the result), so a successful
/// delivery proves both the raw WIT conversion and the public-oplog WIT encoding
/// handle P3 entries.
#[test]
#[tracing::instrument]
async fn oplog_processor_p3_entries(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let client = user.registry_service_client().await;
    let (_, env) = user.app_and_env().await?;

    let (callback_url, received_batches, _callback_server) = start_callback_server().await;

    // HTTP server serving the source worker's P3 HTTP calls
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let host_http_port = listener.local_addr()?.port();
    let http_server = tokio::spawn(
        async move {
            let route = Router::new()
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
                );

            axum::serve(listener, route).await.unwrap();
        }
        .in_current_span(),
    );

    let plugin_component = user
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;

    let oplog_processor_plugin = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "oplog-processor-p3".to_string(),
                version: "v1".to_string(),
                description: "A test".to_string(),
                icon: Base64(Vec::new()),
                homepage: "none".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: plugin_component.id,
                    component_revision: plugin_component.revision,
                }),
            },
        )
        .await?;

    let oplog_processor_plugin_grant = client
        .create_environment_plugin_grant(
            &env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: oplog_processor_plugin.id,
            },
        )
        .await?;

    let mut plugin_params = BTreeMap::new();
    plugin_params.insert("callback-url".to_string(), callback_url.clone());

    let component = user
        .component(&env.id, "golem_it_http_tests_release")
        .name("golem-it:http-tests")
        .with_parametrized_plugin(
            "HttpClient2",
            &oplog_processor_plugin_grant.id,
            0,
            plugin_params.clone(),
        )
        .with_parametrized_plugin(
            "HttpClient4",
            &oplog_processor_plugin_grant.id,
            0,
            plugin_params,
        )
        .store()
        .await?;

    let mut worker_env = HashMap::new();
    worker_env.insert("PORT".to_string(), host_http_port.to_string());

    let http_agent_id = agent_key!("HttpClient2");
    let worker_id = user
        .start_agent_with(
            &component.id,
            http_agent_id.clone(),
            worker_env.clone(),
            Vec::new(),
        )
        .await?;

    // P3 HTTP POST with a streamed request body
    user.invoke_and_await_agent(&component, &http_agent_id, "run", data_value!())
        .await?;

    // P3 HTTP GET with a streamed response body read
    user.invoke_and_await_agent(
        &component,
        &http_agent_id,
        "slow_body_stream",
        data_value!(),
    )
    .await?;

    // A second worker cancels a pending non-idempotent P3 POST (a cancellable
    // `http::client::send` durable call), producing a durable-call `Cancelled`
    // oplog entry
    let cancel_agent_id = agent_key!("HttpClient4");
    let cancel_worker_id = user
        .start_agent_with(
            &component.id,
            cancel_agent_id.clone(),
            worker_env,
            Vec::new(),
        )
        .await?;
    let cancel_result = user
        .invoke_and_await_agent(
            &component,
            &cancel_agent_id,
            "post_and_cancel_before_response",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(cancel_result, "cancelled-before-response");

    // The worker's own oplog must contain the concurrent-durability Start/End entries
    // produced by the P3 HTTP host calls, identified by function name and carrying
    // generic typed-schema-value payloads
    let oplog = user.get_oplog(&worker_id, OplogIndex::INITIAL).await?;

    let mut p3_start_indices = HashSet::new();
    for entry in &oplog {
        if let PublicOplogEntry::Start(params) = &entry.entry
            && params.function_name == "http::client::send"
        {
            assert!(
                params.request.is_some(),
                "P3 `http::client::send` Start entry at {} must carry a typed-schema-value request payload",
                entry.oplog_index
            );
            p3_start_indices.insert(entry.oplog_index.as_u64());
        }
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

    // The cancel worker's oplog must contain the P3 `http::client::send` Start
    // and a matching `Cancelled` entry for the dropped POST. Wait for both of
    // its completed invocations first (agent-initialization +
    // post_and_cancel_before_response) so the cancellation drain is committed.
    wait_for_oplog_completions(
        &user,
        &cancel_worker_id,
        2,
        Duration::from_secs(300),
        &received_batches,
    )
    .await;

    let cancel_oplog = user
        .get_oplog(&cancel_worker_id, OplogIndex::INITIAL)
        .await?;

    let p3_cancel_start_indices: HashSet<u64> = cancel_oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params) if params.function_name == "http::client::send" => {
                assert!(
                    params.request.is_some(),
                    "P3 `http::client::send` Start entry at {} in the cancel worker oplog must carry a typed-schema-value request payload",
                    entry.oplog_index
                );
                Some(entry.oplog_index.as_u64())
            }
            _ => None,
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

    // Wait for the plugin to receive and process all completed invocations
    // (agent-initialization + run + slow_body_stream on the first worker, plus
    // agent-initialization + post_and_cancel_before_response on the cancel
    // worker). Delivery requires the plugin's enrich-oplog-entries call to
    // succeed on every batch, including batches containing the P3
    // Start/End/Cancelled entries and their payloads.
    wait_for_oplog_completions(
        &user,
        &worker_id,
        3,
        Duration::from_secs(300),
        &received_batches,
    )
    .await;

    let all_batches = wait_for_invocations(&received_batches, 5, Duration::from_secs(300)).await;
    let batches: Vec<BatchCallback> = all_batches
        .iter()
        .filter(|b| b.source_worker_id == worker_id.agent_id.to_string())
        .cloned()
        .collect();
    let cancel_batches: Vec<BatchCallback> = all_batches
        .iter()
        .filter(|b| b.source_worker_id == cancel_worker_id.agent_id.to_string())
        .cloned()
        .collect();

    assert_function_names(
        &batches,
        &["agent-initialization", "run", "slow_body_stream"],
    );
    assert_unique_oplog_indices(&batches);
    assert_function_names(
        &cancel_batches,
        &["agent-initialization", "post_and_cancel_before_response"],
    );
    assert_unique_oplog_indices(&cancel_batches);

    // Cross-check the plugin's post-enrichment evidence against the source
    // worker's oplog: the exact P3 `http::client::send` Start/End entries seen
    // in the oplog must have reached the plugin, survived its
    // `enrich-oplog-entries` call, and carried their typed-schema-value payloads
    let durable_evidence: Vec<DurableEntryRecord> = batches
        .iter()
        .flat_map(|b| b.durable_entries.iter().cloned())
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

    http_server.abort();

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

    user_1
        .registry_service_client()
        .await
        .create_permission_share(
            &user_1.account_id.0,
            &PermissionShareCreation {
                target_account_email: user_2.account_email.clone(),
                name: PermissionShareName("plugin-different-env-access".to_string()),
                data: PermissionShareData {
                    lower_positive: vec![
                        format!(
                            "environment({}/{}/{}) @ {} : view :",
                            user_1.account_email.as_str(),
                            env_1.application_name.0,
                            env_1.name.0,
                            user_2.account_email.as_str(),
                        ),
                        format!(
                            "environment({}/{}/{}) @ {} : view-deployment-plan :",
                            user_1.account_email.as_str(),
                            env_1.application_name.0,
                            env_1.name.0,
                            user_2.account_email.as_str(),
                        ),
                        format!(
                            "environment({}/{}/{}) @ {} : deploy :",
                            user_1.account_email.as_str(),
                            env_1.application_name.0,
                            env_1.name.0,
                            user_2.account_email.as_str(),
                        ),
                        format!(
                            "component({}/{}/{}/*) @ {} : create : *",
                            user_1.account_email.as_str(),
                            env_1.application_name.0,
                            env_1.name.0,
                            user_2.account_email.as_str(),
                        ),
                        format!(
                            "component({}/{}/{}/*) @ {} : view : *",
                            user_1.account_email.as_str(),
                            env_1.application_name.0,
                            env_1.name.0,
                            user_2.account_email.as_str(),
                        ),
                        format!(
                            "environment.plugin-grant({}/{}/{}) @ {} : create : *",
                            user_1.account_email.as_str(),
                            env_1.application_name.0,
                            env_1.name.0,
                            user_2.account_email.as_str(),
                        ),
                        format!(
                            "environment.plugin-grant({}/{}/{}) @ {} : view : *",
                            user_1.account_email.as_str(),
                            env_1.application_name.0,
                            env_1.name.0,
                            user_2.account_email.as_str(),
                        ),
                        format!(
                            "environment.plugin-grant({}/{}/{}) @ {} : delete : *",
                            user_1.account_email.as_str(),
                            env_1.application_name.0,
                            env_1.name.0,
                            user_2.account_email.as_str(),
                        ),
                    ],
                    lower_negative: Vec::new(),
                    upper_positive: Vec::new(),
                    upper_negative: Vec::new(),
                },
            },
        )
        .await?;

    let (callback_url, received_batches, _http_server) = start_callback_server().await;

    let plugin_component = user_2
        .component(&env_1.id, "oplog_processor_release")
        .store()
        .await?;

    let oplog_processor_plugin = client_2
        .create_plugin(
            &user_2.account_id.0,
            &PluginRegistrationCreation {
                name: "oplog-processor-1".to_string(),
                version: "v1".to_string(),
                description: "A test".to_string(),
                icon: Base64(Vec::new()),
                homepage: "none".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: plugin_component.id,
                    component_revision: plugin_component.revision,
                }),
            },
        )
        .await?;

    let oplog_processor_plugin_grant = client_2
        .create_environment_plugin_grant(
            &env_1.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: oplog_processor_plugin.id,
            },
        )
        .await?;

    let mut plugin_params = BTreeMap::new();
    plugin_params.insert("callback-url".to_string(), callback_url.clone());

    let component = user_1
        .component(&env_1.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .with_parametrized_plugin(
            "Repository",
            &oplog_processor_plugin_grant.id,
            0,
            plugin_params,
        )
        .store()
        .await?;

    client_2
        .delete_environment_plugin_grant(&oplog_processor_plugin_grant.id.0)
        .await?;
    client_2.delete_plugin(&oplog_processor_plugin.id.0).await?;

    let repo_id = agent_key!("Repository", "worker1");
    let worker_id = user_1.start_agent(&component.id, repo_id.clone()).await?;

    user_1
        .invoke_and_await_agent(
            &component,
            &repo_id,
            "add",
            data_value!("G1000", "Golem T-Shirt M"),
        )
        .await?;

    user_1
        .invoke_and_await_agent(
            &component,
            &repo_id,
            "add",
            data_value!("G1001", "Golem Cloud Subscription 1y"),
        )
        .await?;

    user_1
        .invoke_and_await_agent(
            &component,
            &repo_id,
            "add",
            data_value!("G1002", "Mud Golem"),
        )
        .await?;

    // Phase 1: wait for the worker oplog to show all 4 completed invocations
    // (1 agent-initialization + 3 add calls)
    wait_for_oplog_completions(
        &user_1,
        &worker_id,
        4,
        Duration::from_secs(120),
        &received_batches,
    )
    .await;

    // Phase 2: wait for the oplog processor callbacks to arrive
    let batches = wait_for_invocations(&received_batches, 4, Duration::from_secs(120)).await;
    assert_function_names(&batches, &["agent-initialization", "add", "add", "add"]);
    assert_unique_oplog_indices(&batches);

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
    let client = user.registry_service_client().await;
    let (tool_url, tool_batches, _tool_server) = start_callback_server().await;
    let (middleware_url, middleware_batches, _middleware_server) = start_callback_server().await;
    let (baseline_url, baseline_batches, _baseline_server) = start_callback_server().await;
    let processor = user
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;
    let mut installations = Vec::new();
    for (name, url) in [
        ("tool", tool_url),
        ("middleware", middleware_url),
        ("baseline", baseline_url),
    ] {
        let plugin = client
            .create_plugin(
                &user.account_id.0,
                &PluginRegistrationCreation {
                    name: format!("standalone-{name}"),
                    version: "v1".into(),
                    description: "Standalone processor recipient".into(),
                    icon: Base64(Vec::new()),
                    homepage: "none".into(),
                    spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                        component_id: processor.id,
                        component_revision: processor.revision,
                    }),
                },
            )
            .await?;
        let grant = client
            .create_environment_plugin_grant(
                &env.id.0,
                &EnvironmentPluginGrantCreation {
                    plugin_registration_id: plugin.id,
                },
            )
            .await?;
        installations.push(PluginInstallation {
            installation_name: name.to_string(),
            source: PluginInstallationSource::Grant(PluginGrantSource {
                environment_plugin_grant_id: grant.id,
            }),
            priority: PluginPriority(0),
            parameters: BTreeMap::from([("callback-url".into(), url)]),
        });
    }
    let provision = |installation| ToolProvisionConfigUpdate {
        config: None,
        env: None,
        plugin_updates: vec![PluginInstallationAction::Install(installation)],
        files_to_add_or_update: BTreeMap::new(),
        files_to_remove: Vec::new(),
        file_permission_updates: BTreeMap::new(),
    };
    let caller = user
        .component(&env.id, "golem_it_tool_streaming_rust_caller_release")
        .name("standalone-processors:caller")
        .store()
        .await?;
    let provider = user
        .component(&env.id, "golem_it_tool_streaming_rust_provider_release")
        .name("standalone-processors:provider")
        .with_tool_agent_binding("streaming", "ToolStreamingCaller")?
        .store()
        .await?;
    let middleware = user
        .component(&env.id, "golem_it_tool_streaming_rust_middleware_release")
        .store()
        .await?;
    let middleware_name = "streaming-universal-pass-through";
    let empty_update = |revision| ComponentUpdate {
        current_revision: revision,
        package_metadata: None,
        config_schema: None,
        component_provision_config: None,
        agent_types: None,
        agent_type_provision_config_updates: None,
        tools: None,
        tool_deployment_config_updates: None,
        tool_middlewares: None,
        tool_middleware_provision_config_updates: None,
        allow_incompatible_config: false,
    };
    let mut update = empty_update(middleware.revision);
    update.tool_middleware_provision_config_updates = Some(BTreeMap::from([(
        middleware_name.try_into().unwrap(),
        provision(installations[1].clone()),
    )]));
    client
        .update_component(&middleware.id.0, &update, None::<Vec<u8>>, None::<Vec<u8>>)
        .await?;
    let mut update = empty_update(caller.revision);
    update.component_provision_config = Some(ComponentProvisionConfigCreation {
        initial_permissions: default_test_agent_initial_permissions_for_account(
            user.account_email.clone(),
        ),
        plugin_installations: vec![installations[2].clone()],
        ..Default::default()
    });
    client
        .update_component(&caller.id.0, &update, None::<Vec<u8>>, None::<Vec<u8>>)
        .await?;
    let mut update = empty_update(provider.revision);
    update.tool_deployment_config_updates = Some(BTreeMap::from([(
        "streaming".try_into().unwrap(),
        ToolDeploymentConfigUpdate {
            provision: Some(provision(installations[0].clone())),
            environment_binding: Default::default(),
            component_bindings: Some(BTreeMap::from([(
                caller.component_name.clone(),
                ToolBindingInput {
                    middleware: Some(vec![ToolMiddlewareInstallation {
                        name: middleware_name.try_into().unwrap(),
                        version: None,
                        parameters: golem_common::model::json::NormalizedJsonValue::new(
                            serde_json::json!({}),
                        ),
                        account: None,
                        secret_keys_readable: None,
                        secret_keys_revealable: None,
                        filesystem_access: Default::default(),
                    }]),
                    ..Default::default()
                },
            )])),
            agent_bindings: None,
        },
    )]));
    client
        .update_component(&provider.id.0, &update, None::<Vec<u8>>, None::<Vec<u8>>)
        .await?;
    user.deploy_environment(env.id).await?;

    let input: ExternalTypedSchemaValue = StandaloneProcessorInput {
        value: "processor-recipients".into(),
    }
    .into_typed_schema_value()?
    .try_into()
    .map_err(anyhow::Error::msg)?;
    let service = deps.worker_service();
    let response = service
        .base_http_client()
        .await
        .post(format!(
            "http://{}:{}/v1/runtime/envs/{}/invoke-tool",
            service.http_host(),
            service.http_port(),
            env.id,
        ))
        .bearer_auth(user.token.secret())
        .header("Idempotency-Key", "standalone-processors")
        .json(&serde_json::json!({
            "componentId": caller.id,
            "toolName": "streaming", "commandPath": ["no-stream"],
            "input": input, "mode": "await",
        }))
        .send()
        .await?;
    let status = response.status();
    let invocation_id = response
        .headers()
        .get("Golem-Invocation-Id")
        .context("standalone invocation receipt")?
        .to_str()?
        .parse::<golem_common::model::OwnedInvocationId>()
        .map_err(anyhow::Error::msg)?;
    let body = response.text().await?;
    anyhow::ensure!(
        status.is_success(),
        "standalone invocation returned {status}: {body}"
    );
    assert!(body.contains("no-stream:processor-recipients"), "{body}");

    wait_for_invocations(&tool_batches, 1, STANDALONE_PROCESSOR_CALLBACK_TIMEOUT).await;
    wait_for_invocations(
        &middleware_batches,
        1,
        STANDALONE_PROCESSOR_CALLBACK_TIMEOUT,
    )
    .await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let tool = tool_batches.lock().unwrap().clone();
    let middleware = middleware_batches.lock().unwrap().clone();
    assert_function_names(&tool, &["external-tool"]);
    assert_function_names(&middleware, &["external-tool"]);
    assert_unique_oplog_indices(&tool);
    assert_unique_oplog_indices(&middleware);
    assert_eq!(tool[0].source_worker_id, middleware[0].source_worker_id);
    assert_eq!(tool[0].agent_type, None);
    let source = OwnedAgentId {
        environment_id: env.id,
        agent_id: tool[0].source_worker_id.parse()?,
    };
    let oplog = user.get_oplog(&source, OplogIndex::INITIAL).await?;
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
            installations[0].installation_name.as_str(),
            installations[1].installation_name.as_str(),
        ])
    );
    let finishes: Vec<_> = oplog
        .iter()
        .filter_map(|entry| {
            matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
                .then_some(entry.oplog_index.as_u64())
        })
        .collect();
    for batches in [&tool, &middleware] {
        assert!(batches.iter().all(|batch| {
            batch.source_worker_id == tool[0].source_worker_id && batch.agent_type.is_none()
        }));
        assert_eq!(
            batches
                .iter()
                .flat_map(|batch| batch
                    .invocations
                    .iter()
                    .map(|invocation| invocation.oplog_index))
                .collect::<Vec<_>>(),
            finishes
        );
    }
    assert!(
        baseline_batches.lock().unwrap().is_empty(),
        "component baseline must not receive standalone tool entries"
    );
    Ok(())
}

// ============================================================================
// E3: Executor crash after confirmed flush — no entry loss or duplicates
// ============================================================================

#[test]
#[tracing::instrument]
async fn oplog_processor_crash_after_confirmed_flush(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let client = user.registry_service_client().await;
    let (_, env) = user.app_and_env().await?;

    let (callback_url, received_batches, _http_server) = start_callback_server().await;

    let plugin_component = user
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;
    let oplog_processor_plugin = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "oplog-processor-1".to_string(),
                version: "v1".to_string(),
                description: "A test".to_string(),
                icon: Base64(Vec::new()),
                homepage: "none".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: plugin_component.id,
                    component_revision: plugin_component.revision,
                }),
            },
        )
        .await?;
    let oplog_processor_plugin_grant = client
        .create_environment_plugin_grant(
            &env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: oplog_processor_plugin.id,
            },
        )
        .await?;

    let mut plugin_params = BTreeMap::new();
    plugin_params.insert("callback-url".to_string(), callback_url.clone());

    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .with_parametrized_plugin(
            "Repository",
            &oplog_processor_plugin_grant.id,
            0,
            plugin_params,
        )
        .store()
        .await?;

    let repo_id = agent_key!("Repository", "worker1");
    let worker_id = user.start_agent(&component.id, repo_id.clone()).await?;

    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1000", "Golem T-Shirt M"),
    )
    .await?;
    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1001", "Golem Cloud Subscription 1y"),
    )
    .await?;
    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1002", "Mud Golem"),
    )
    .await?;

    // Phase 1: wait for the worker oplog to show all 4 completed invocations
    // (1 agent-initialization + 3 add calls).
    // This is only a readiness/diagnostic step; callback receipt remains the
    // semantic pre-crash gate.
    wait_for_oplog_completions(
        &user,
        &worker_id,
        4,
        Duration::from_secs(120),
        &received_batches,
    )
    .await;

    // Phase 2: wait for the oplog processor callbacks to arrive — this is the
    // real pre-crash confirmation gate (confirmed external delivery).
    let _ = wait_for_invocations(&received_batches, 4, Duration::from_secs(120)).await;
    // Small buffer to let any async confirmation complete
    tokio::time::sleep(Duration::from_secs(2)).await;

    // Crash both user worker and oplog processor plugin worker via simulated_crash
    crash_user_and_plugin_workers(&user, &worker_id).await;
    user.wait_for_statuses(
        &worker_id,
        &[AgentStatus::Idle, AgentStatus::Running],
        Duration::from_secs(60),
    )
    .await?;

    // Invoke once more after recovery
    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1003", "Post-crash item"),
    )
    .await?;

    let batches = wait_for_invocations(&received_batches, 5, Duration::from_secs(120)).await;
    assert_function_names(
        &batches,
        &["agent-initialization", "add", "add", "add", "add"],
    );
    assert_unique_oplog_indices(&batches);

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

#[test]
#[tracing::instrument]
async fn oplog_processor_crash_stress(
    deps: &EnvBasedTestDependencies,
    cluster_control: &WorkerExecutorClusterControlStub,
) -> anyhow::Result<()> {
    const CRASH_ROUNDS: usize = 5;
    const INVOCATIONS_PER_ROUND: usize = 2;

    let user = deps.user().await?;
    let client = user.registry_service_client().await;
    let (_, env) = user.app_and_env().await?;

    let (callback_url, received_batches, _http_server) = start_callback_server().await;

    let plugin_component = user
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;
    let oplog_processor_plugin = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "oplog-processor-stress".to_string(),
                version: "v1".to_string(),
                description: "Stress test plugin".to_string(),
                icon: Base64(Vec::new()),
                homepage: "none".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: plugin_component.id,
                    component_revision: plugin_component.revision,
                }),
            },
        )
        .await?;
    let oplog_processor_plugin_grant = client
        .create_environment_plugin_grant(
            &env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: oplog_processor_plugin.id,
            },
        )
        .await?;

    let mut plugin_params = BTreeMap::new();
    plugin_params.insert("callback-url".to_string(), callback_url.clone());

    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .with_parametrized_plugin(
            "Repository",
            &oplog_processor_plugin_grant.id,
            0,
            plugin_params,
        )
        .store()
        .await?;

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

    // Give the plugin worker time to process the initial batches
    tokio::time::sleep(Duration::from_secs(10)).await;

    // Phase 2: Restart executor(s) with very high flush thresholds to disable
    // automatic flushing. Entries will accumulate in ForwardingOplog's in-memory
    // buffer and never be sent to the plugin worker.
    tracing::info!("Restarting executor(s) with high flush thresholds...");
    cluster_control
        .kill_all_and_wait(60_000)
        .await
        .map_err(anyhow::Error::msg)?;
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

    // Wait for the worker to recover after executor restart
    user.wait_for_statuses(
        &worker_id,
        &[AgentStatus::Idle, AgentStatus::Running],
        Duration::from_secs(60),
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
        crash_user_and_plugin_workers(&user, &worker_id).await;

        // Wait for recovery before next round
        user.wait_for_statuses(
            &worker_id,
            &[AgentStatus::Idle, AgentStatus::Running],
            Duration::from_secs(60),
        )
        .await?;
    }

    // Phase 4: Restart executor(s) with default thresholds so that recovery
    // can replay missed entries and new invocations flush promptly.
    tracing::info!("Restarting executor(s) with default flush thresholds...");
    cluster_control
        .kill_all_and_wait(60_000)
        .await
        .map_err(anyhow::Error::msg)?;
    cluster_control.restart_all().await;

    // Wait for the worker to recover after executor restart
    user.wait_for_statuses(
        &worker_id,
        &[AgentStatus::Idle, AgentStatus::Running],
        Duration::from_secs(60),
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

    let batches = match tokio::time::timeout(Duration::from_secs(90), async {
        loop {
            let b = received_batches.lock().unwrap().clone();
            if invocation_count(&b) >= expected_total_callbacks {
                return b;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    })
    .await
    {
        Ok(b) => b,
        Err(_) => {
            // Timed out — collect whatever we have
            received_batches.lock().unwrap().clone()
        }
    };

    let fn_names = extract_function_names(&batches);
    let add_count = fn_names.iter().filter(|f| *f == "add").count();
    let unknown_count = fn_names.iter().filter(|f| *f == "unknown").count();
    let init_count = fn_names
        .iter()
        .filter(|f| *f == "agent-initialization")
        .count();

    // Count completed adds in the oplog via InvocationFinished entries
    let oplog = user.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let completed_invocations_in_oplog = oplog
        .iter()
        .filter(|entry| format!("{:?}", entry.entry).contains("InvocationFinished"))
        .count();
    // Subtract 1 for agent-initialization's InvocationFinished
    let completed_adds_in_oplog = completed_invocations_in_oplog.saturating_sub(1);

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
        invocation_count(&batches),
    );

    // No duplicate oplog indices ever
    assert_unique_oplog_indices(&batches);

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

#[test]
#[tracing::instrument]
async fn oplog_processor_no_duplicates_after_crash(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let client = user.registry_service_client().await;
    let (_, env) = user.app_and_env().await?;

    let (callback_url, received_batches, _http_server) = start_callback_server().await;

    let plugin_component = user
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;
    let oplog_processor_plugin = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "oplog-processor-1".to_string(),
                version: "v1".to_string(),
                description: "A test".to_string(),
                icon: Base64(Vec::new()),
                homepage: "none".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: plugin_component.id,
                    component_revision: plugin_component.revision,
                }),
            },
        )
        .await?;
    let oplog_processor_plugin_grant = client
        .create_environment_plugin_grant(
            &env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: oplog_processor_plugin.id,
            },
        )
        .await?;

    let mut plugin_params = BTreeMap::new();
    plugin_params.insert("callback-url".to_string(), callback_url.clone());

    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .with_parametrized_plugin(
            "Repository",
            &oplog_processor_plugin_grant.id,
            0,
            plugin_params,
        )
        .store()
        .await?;

    let repo_id = agent_key!("Repository", "worker1");
    let worker_id = user.start_agent(&component.id, repo_id.clone()).await?;

    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1000", "Golem T-Shirt M"),
    )
    .await?;
    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1001", "Golem Cloud Subscription 1y"),
    )
    .await?;
    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1002", "Mud Golem"),
    )
    .await?;

    // Phase 1: wait for the worker oplog to show all 4 completed invocations
    // (1 agent-initialization + 3 add calls).
    wait_for_oplog_completions(
        &user,
        &worker_id,
        4,
        Duration::from_secs(120),
        &received_batches,
    )
    .await;

    // Phase 2: wait for the oplog processor callbacks to arrive before crashing.
    let _ = wait_for_invocations(&received_batches, 4, Duration::from_secs(120)).await;
    tokio::time::sleep(Duration::from_secs(10)).await;

    // Crash both user worker and oplog processor plugin worker via simulated_crash
    crash_user_and_plugin_workers(&user, &worker_id).await;
    user.wait_for_statuses(
        &worker_id,
        &[AgentStatus::Idle, AgentStatus::Running],
        Duration::from_secs(60),
    )
    .await?;

    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1003", "Another Item"),
    )
    .await?;

    wait_for_oplog_completions(
        &user,
        &worker_id,
        5,
        Duration::from_secs(120),
        &received_batches,
    )
    .await;

    let batches = wait_for_invocations(&received_batches, 5, Duration::from_secs(120)).await;
    assert_function_names(
        &batches,
        &["agent-initialization", "add", "add", "add", "add"],
    );
    // With exactly-once semantics, there should be no duplicate oplog indices.
    // May fail with current best-effort delivery — documents desired behavior.
    assert_unique_oplog_indices(&batches);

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
    let client = user.registry_service_client().await;
    let (_, env) = user.app_and_env().await?;

    let (callback_url_a, received_a, _server_a) = start_callback_server().await;
    let (callback_url_b, received_b, _server_b) = start_callback_server().await;

    let plugin_component = user
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;

    // Both installations use the same registration and grant.
    let plugin_a = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "oplog-processor-a".to_string(),
                version: "v1".to_string(),
                description: "Plugin A".to_string(),
                icon: Base64(Vec::new()),
                homepage: "none".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: plugin_component.id,
                    component_revision: plugin_component.revision,
                }),
            },
        )
        .await?;
    let grant_a = client
        .create_environment_plugin_grant(
            &env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: plugin_a.id,
            },
        )
        .await?;

    let mut params_a = BTreeMap::new();
    params_a.insert("callback-url".to_string(), callback_url_a);
    let mut params_b = BTreeMap::new();
    params_b.insert("callback-url".to_string(), callback_url_b);

    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .with_parametrized_plugin("Repository", &grant_a.id, 0, params_a)
        .with_parametrized_plugin("Repository", &grant_a.id, 1, params_b)
        .store()
        .await?;

    let repo_id = agent_key!("Repository", "worker1");
    let worker_id = user.start_agent(&component.id, repo_id.clone()).await?;

    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1000", "Golem T-Shirt M"),
    )
    .await?;
    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1001", "Golem Cloud Subscription 1y"),
    )
    .await?;
    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1002", "Mud Golem"),
    )
    .await?;

    // Phase 1: wait for the worker oplog to show all 4 completed invocations
    // (1 agent-initialization + 3 add calls)
    wait_for_oplog_completions(&user, &worker_id, 4, Duration::from_secs(120), &received_a).await;

    // Phase 2: wait for both plugin callback collectors under one shared deadline
    let (batches_a, batches_b) =
        wait_for_invocations_both(&received_a, &received_b, 4, Duration::from_secs(120)).await;

    assert_function_names(&batches_a, &["agent-initialization", "add", "add", "add"]);
    assert_function_names(&batches_b, &["agent-initialization", "add", "add", "add"]);
    assert_unique_oplog_indices(&batches_a);
    assert_unique_oplog_indices(&batches_b);

    let oplog = user.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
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

    let (new_url, received_updated, _server_updated) = start_callback_server().await;
    let updated = user
        .update_component_with(
            &component.id,
            component.revision,
            None,
            Some(BTreeMap::from([(
                AgentTypeName("Repository".to_string()),
                AgentTypeProvisionConfigUpdate {
                    plugin_updates: vec![PluginInstallationAction::Update(
                        PluginInstallationUpdate {
                            installation_name: "processor-0".to_string(),
                            refresh_component: false,
                            new_priority: None,
                            new_parameters: Some(BTreeMap::from([(
                                "callback-url".to_string(),
                                new_url,
                            )])),
                        },
                    )],
                    ..Default::default()
                },
            )])),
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
    user.auto_update_worker(&worker_id, updated.revision, false)
        .await?;
    user.wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(30))
        .await?;
    user.invoke_and_await_agent(
        &updated,
        &repo_id,
        "add",
        data_value!("G1003", "New revision"),
    )
    .await?;
    let updated_batches =
        wait_for_invocations(&received_updated, 1, Duration::from_secs(120)).await;
    assert_function_names(&updated_batches, &["add"]);
    let unchanged_batches = wait_for_invocations(&received_b, 5, Duration::from_secs(120)).await;
    assert_function_names(
        &unchanged_batches,
        &["agent-initialization", "add", "add", "add", "add"],
    );
    assert_function_names(
        &received_a.lock().unwrap(),
        &["agent-initialization", "add", "add", "add"],
    );
    assert_eq!(find_plugin_workers(&user, &worker_id).await.len(), 2);

    Ok(())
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
    let client = user.registry_service_client().await;
    let (_, env) = user.app_and_env().await?;

    // Plugin A: working callback
    let (callback_url_a, received_a, _server_a) = start_callback_server().await;

    let plugin_component = user
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;

    let plugin_a = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "oplog-processor-good".to_string(),
                version: "v1".to_string(),
                description: "Working plugin".to_string(),
                icon: Base64(Vec::new()),
                homepage: "none".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: plugin_component.id,
                    component_revision: plugin_component.revision,
                }),
            },
        )
        .await?;
    let grant_a = client
        .create_environment_plugin_grant(
            &env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: plugin_a.id,
            },
        )
        .await?;

    // Plugin B: unreachable callback URL — will fail fast on connection refused
    let plugin_b = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "oplog-processor-bad".to_string(),
                version: "v1".to_string(),
                description: "Failing plugin".to_string(),
                icon: Base64(Vec::new()),
                homepage: "none".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: plugin_component.id,
                    component_revision: plugin_component.revision,
                }),
            },
        )
        .await?;
    let grant_b = client
        .create_environment_plugin_grant(
            &env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: plugin_b.id,
            },
        )
        .await?;

    let mut params_a = BTreeMap::new();
    params_a.insert("callback-url".to_string(), callback_url_a);
    let mut params_b = BTreeMap::new();
    params_b.insert(
        "callback-url".to_string(),
        "http://127.0.0.1:1/fail".to_string(),
    );

    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .with_parametrized_plugin("Repository", &grant_a.id, 0, params_a)
        .with_parametrized_plugin("Repository", &grant_b.id, 1, params_b)
        .store()
        .await?;

    let repo_id = agent_key!("Repository", "worker1");
    let worker_id = user.start_agent(&component.id, repo_id.clone()).await?;

    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1000", "Golem T-Shirt M"),
    )
    .await?;
    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1001", "Golem Cloud Subscription 1y"),
    )
    .await?;
    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1002", "Mud Golem"),
    )
    .await?;

    // Plugin A must receive exactly the expected entries with no duplicates.
    // Current bug: re-buffer on partial failure (plugin B fails) causes plugin A
    // to receive duplicate entries.
    wait_for_oplog_completions(&user, &worker_id, 4, Duration::from_secs(120), &received_a).await;
    let batches_a = wait_for_invocations(&received_a, 4, Duration::from_secs(120)).await;
    assert_function_names(&batches_a, &["agent-initialization", "add", "add", "add"]);
    assert_unique_oplog_indices(&batches_a);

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
    let client = user.registry_service_client().await;
    let (_, env) = user.app_and_env().await?;

    let (callback_url, received_batches, _http_server) = start_callback_server().await;

    // Create component WITHOUT plugin
    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;

    let repo_id = agent_key!("Repository", "worker1");
    let worker_id = user.start_agent(&component.id, repo_id.clone()).await?;

    // Invoke twice BEFORE plugin is activated
    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1000", "Golem T-Shirt M"),
    )
    .await?;
    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1001", "Golem Cloud Subscription 1y"),
    )
    .await?;

    // Now register plugin and add it to the component
    let plugin_component = user
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;
    let oplog_processor_plugin = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "oplog-processor-1".to_string(),
                version: "v1".to_string(),
                description: "A test".to_string(),
                icon: Base64(Vec::new()),
                homepage: "none".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: plugin_component.id,
                    component_revision: plugin_component.revision,
                }),
            },
        )
        .await?;
    let oplog_processor_plugin_grant = client
        .create_environment_plugin_grant(
            &env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: oplog_processor_plugin.id,
            },
        )
        .await?;

    let mut plugin_params = BTreeMap::new();
    plugin_params.insert("callback-url".to_string(), callback_url.clone());

    let latest = user.get_latest_component_revision(&component.id).await?;
    let updated_component = user
        .update_component_with(
            &component.id,
            latest.revision,
            None,
            Some(std::collections::BTreeMap::from([(
                golem_common::model::agent::AgentTypeName("Repository".to_string()),
                golem_common::model::component::AgentTypeProvisionConfigUpdate {
                    plugin_updates: vec![PluginInstallationAction::Install(PluginInstallation {
                        installation_name: "processor".to_string(),
                        source: PluginInstallationSource::Grant(PluginGrantSource {
                            environment_plugin_grant_id: oplog_processor_plugin_grant.id,
                        }),
                        priority: PluginPriority(0),
                        parameters: plugin_params,
                    })],
                    ..Default::default()
                },
            )])),
            Vec::new(),
        )
        .await?;

    user.auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    user.wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(30))
        .await?;

    // Invoke twice AFTER plugin is activated
    user.invoke_and_await_agent(
        &updated_component,
        &repo_id,
        "add",
        data_value!("G1002", "Mud Golem"),
    )
    .await?;
    user.invoke_and_await_agent(
        &updated_component,
        &repo_id,
        "add",
        data_value!("G1003", "Another Item"),
    )
    .await?;

    // Plugin should only receive post-activation entries, NOT the 2 pre-activation adds.
    // Total completed invocations in the user worker oplog are now:
    // 1 agent-initialization + 2 pre-activation adds + 2 post-activation adds.
    wait_for_oplog_completions(
        &user,
        &worker_id,
        5,
        Duration::from_secs(120),
        &received_batches,
    )
    .await;
    let batches = wait_for_invocations(&received_batches, 2, Duration::from_secs(120)).await;
    let fn_names = extract_function_names(&batches);
    assert_eq!(
        fn_names.iter().filter(|f| f.as_str() == "add").count(),
        2,
        "Expected exactly 2 post-activation add callbacks (no pre-activation leakage), got: {:?}",
        fn_names
    );
    assert_unique_oplog_indices(&batches);

    Ok(())
}

// ============================================================================
// E9: Plugin deactivation — no delivery after uninstall
// ============================================================================

#[test]
#[tracing::instrument]
async fn oplog_processor_deactivation(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let client = user.registry_service_client().await;
    let (_, env) = user.app_and_env().await?;

    let (callback_url, received_batches, _http_server) = start_callback_server().await;

    let plugin_component = user
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;
    let oplog_processor_plugin = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "oplog-processor-1".to_string(),
                version: "v1".to_string(),
                description: "A test".to_string(),
                icon: Base64(Vec::new()),
                homepage: "none".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: plugin_component.id,
                    component_revision: plugin_component.revision,
                }),
            },
        )
        .await?;
    let oplog_processor_plugin_grant = client
        .create_environment_plugin_grant(
            &env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: oplog_processor_plugin.id,
            },
        )
        .await?;

    let mut plugin_params = BTreeMap::new();
    plugin_params.insert("callback-url".to_string(), callback_url.clone());

    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .with_parametrized_plugin(
            "Repository",
            &oplog_processor_plugin_grant.id,
            0,
            plugin_params,
        )
        .store()
        .await?;

    let repo_id = agent_key!("Repository", "worker1");
    let worker_id = user.start_agent(&component.id, repo_id.clone()).await?;

    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1000", "Golem T-Shirt M"),
    )
    .await?;
    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1001", "Golem Cloud Subscription 1y"),
    )
    .await?;
    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1002", "Mud Golem"),
    )
    .await?;

    // Phase 1: wait for the worker oplog to show all 4 completed baseline invocations.
    wait_for_oplog_completions(
        &user,
        &worker_id,
        4,
        Duration::from_secs(120),
        &received_batches,
    )
    .await;

    // Phase 2: wait for the initial callbacks to arrive before uninstalling the plugin.
    let batches = wait_for_invocations(&received_batches, 4, Duration::from_secs(120)).await;
    assert_function_names(&batches, &["agent-initialization", "add", "add", "add"]);
    let pre_deactivation_count = invocation_count(&batches);

    // Uninstall the plugin via component update
    let latest = user.get_latest_component_revision(&component.id).await?;
    let updated_component = user
        .update_component_with(
            &component.id,
            latest.revision,
            None,
            Some(std::collections::BTreeMap::from([(
                golem_common::model::agent::AgentTypeName("Repository".to_string()),
                golem_common::model::component::AgentTypeProvisionConfigUpdate {
                    plugin_updates: vec![PluginInstallationAction::Uninstall(
                        PluginUninstallation {
                            installation_name: "processor-0".to_string(),
                        },
                    )],
                    ..Default::default()
                },
            )])),
            Vec::new(),
        )
        .await?;

    user.auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    user.wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(30))
        .await?;

    // Invoke after deactivation
    user.invoke_and_await_agent(
        &updated_component,
        &repo_id,
        "add",
        data_value!("G1003", "Post-deactivation item 1"),
    )
    .await?;
    user.invoke_and_await_agent(
        &updated_component,
        &repo_id,
        "add",
        data_value!("G1004", "Post-deactivation item 2"),
    )
    .await?;

    // Wait and verify no new callbacks arrived
    tokio::time::sleep(Duration::from_secs(15)).await;
    let final_batches = received_batches.lock().unwrap().clone();
    let final_count = invocation_count(&final_batches);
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
    let client = user.registry_service_client().await;
    let (_, env) = user.app_and_env().await?;

    let (callback_url, received_batches, _http_server) = start_callback_server().await;

    let plugin_component = user
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;
    let oplog_processor_plugin = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "oplog-processor-1".to_string(),
                version: "v1".to_string(),
                description: "A test".to_string(),
                icon: Base64(Vec::new()),
                homepage: "none".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: plugin_component.id,
                    component_revision: plugin_component.revision,
                }),
            },
        )
        .await?;
    let oplog_processor_plugin_grant = client
        .create_environment_plugin_grant(
            &env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: oplog_processor_plugin.id,
            },
        )
        .await?;

    let mut plugin_params = BTreeMap::new();
    plugin_params.insert("callback-url".to_string(), callback_url.clone());

    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .with_parametrized_plugin(
            "Repository",
            &oplog_processor_plugin_grant.id,
            0,
            plugin_params,
        )
        .store()
        .await?;

    let repo_id = agent_key!("Repository", "worker1");
    let worker_id = user.start_agent(&component.id, repo_id.clone()).await?;

    // Just one invocation (+ init) — small batch, must be delivered by timer (5s)
    // not by commit-count threshold (MAX_COMMIT_COUNT=3).
    let t0 = tokio::time::Instant::now();
    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1000", "Golem T-Shirt M"),
    )
    .await?;
    let invoke_done = t0.elapsed();

    wait_for_oplog_completions(
        &user,
        &worker_id,
        2,
        Duration::from_secs(120),
        &received_batches,
    )
    .await;
    let batches = wait_for_invocations(&received_batches, 2, Duration::from_secs(120)).await;
    let callback_arrived = t0.elapsed();
    let fn_names = extract_function_names(&batches);
    assert!(fn_names.contains(&"agent-initialization".to_string()));
    assert!(fn_names.contains(&"add".to_string()));
    assert_unique_oplog_indices(&batches);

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
    let client = user.registry_service_client().await;
    let (_, env) = user.app_and_env().await?;

    let (callback_url, received_batches, _http_server) = start_callback_server().await;

    let plugin_component = user
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;
    let oplog_processor_plugin = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "oplog-processor-1".to_string(),
                version: "v1".to_string(),
                description: "A test".to_string(),
                icon: Base64(Vec::new()),
                homepage: "none".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: plugin_component.id,
                    component_revision: plugin_component.revision,
                }),
            },
        )
        .await?;
    let oplog_processor_plugin_grant = client
        .create_environment_plugin_grant(
            &env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: oplog_processor_plugin.id,
            },
        )
        .await?;

    let mut plugin_params = BTreeMap::new();
    plugin_params.insert("callback-url".to_string(), callback_url.clone());

    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .with_parametrized_plugin(
            "Repository",
            &oplog_processor_plugin_grant.id,
            0,
            plugin_params,
        )
        .store()
        .await?;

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
    let batches = wait_for_invocations(&received_batches, 1 + n, Duration::from_secs(120)).await;

    let fn_names = extract_function_names(&batches);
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
    assert_unique_oplog_indices(&batches);

    Ok(())
}

// ============================================================================
// E12: No resend after confirmed delivery
// ============================================================================

#[test]
#[tracing::instrument]
async fn oplog_processor_no_resend_after_confirmed(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let client = user.registry_service_client().await;
    let (_, env) = user.app_and_env().await?;

    let (callback_url, received_batches, _http_server) = start_callback_server().await;

    let plugin_component = user
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;
    let oplog_processor_plugin = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "oplog-processor-1".to_string(),
                version: "v1".to_string(),
                description: "A test".to_string(),
                icon: Base64(Vec::new()),
                homepage: "none".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: plugin_component.id,
                    component_revision: plugin_component.revision,
                }),
            },
        )
        .await?;
    let oplog_processor_plugin_grant = client
        .create_environment_plugin_grant(
            &env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: oplog_processor_plugin.id,
            },
        )
        .await?;

    let mut plugin_params = BTreeMap::new();
    plugin_params.insert("callback-url".to_string(), callback_url.clone());

    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .with_parametrized_plugin(
            "Repository",
            &oplog_processor_plugin_grant.id,
            0,
            plugin_params,
        )
        .store()
        .await?;

    let repo_id = agent_key!("Repository", "worker1");
    let worker_id = user.start_agent(&component.id, repo_id.clone()).await?;

    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1000", "Golem T-Shirt M"),
    )
    .await?;
    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1001", "Golem Cloud Subscription 1y"),
    )
    .await?;
    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1002", "Mud Golem"),
    )
    .await?;

    // Phase 1: wait for the worker oplog to show all 4 completed invocations
    // (1 agent-initialization + 3 add calls).
    // This is only a readiness/diagnostic step; callback receipt remains the
    // semantic pre-crash gate.
    wait_for_oplog_completions(
        &user,
        &worker_id,
        4,
        Duration::from_secs(120),
        &received_batches,
    )
    .await;

    // Phase 2: wait for the oplog processor callbacks to arrive — this is the
    // real pre-crash confirmation gate (confirmed external delivery).
    let _ = wait_for_invocations(&received_batches, 4, Duration::from_secs(120)).await;
    // Extra sleep to ensure flush + any confirmation is done
    tokio::time::sleep(Duration::from_secs(5)).await;

    // Crash both user worker and oplog processor plugin worker via simulated_crash
    crash_user_and_plugin_workers(&user, &worker_id).await;
    user.wait_for_statuses(
        &worker_id,
        &[AgentStatus::Idle, AgentStatus::Running],
        Duration::from_secs(60),
    )
    .await?;

    // Wait to see if any resends happen
    tokio::time::sleep(Duration::from_secs(15)).await;
    let final_batches = received_batches.lock().unwrap().clone();
    let final_count = invocation_count(&final_batches);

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
    let client = user.registry_service_client().await;
    let (_, env) = user.app_and_env().await?;

    let (callback_url, _received_batches, _http_server) = start_callback_server().await;

    let plugin_component = user
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;
    let plugin = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: PLUGIN_NAME.to_string(),
                version: "v1".to_string(),
                description: "A test".to_string(),
                icon: Base64(Vec::new()),
                homepage: "none".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: plugin_component.id,
                    component_revision: plugin_component.revision,
                }),
            },
        )
        .await?;
    let grant = client
        .create_environment_plugin_grant(
            &env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: plugin.id,
            },
        )
        .await?;

    let parameters = BTreeMap::from([
        ("callback-url".to_string(), callback_url),
        ("marker".to_string(), MARKER.to_string()),
    ]);
    let component = user
        .component(&env.id, "golem_it_host_api_tests_release")
        .name("golem-it:host-api-tests")
        .with_parametrized_plugin("GolemHostApi", &grant.id, 0, parameters)
        .store()
        .await?;
    let agent_id = agent_key!("GolemHostApi", "guest-oplog-read");
    let worker_id = user.start_agent(&component.id, agent_id.clone()).await?;

    assert_eq!(
        user.invoke_and_await_agent(
            &component,
            &agent_id,
            "read_own_oplog_result",
            data_value!()
        )
        .await?
        .into_typed::<Result<(), String>>()?,
        Ok(())
    );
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
                && plugin.parameters.get("marker").map(String::as_str) == Some(MARKER)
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
    cluster_control
        .kill_all_and_wait(60_000)
        .await
        .map_err(anyhow::Error::msg)?;
    cluster_control.restart_all().await;
    user.wait_for_statuses(
        &worker_id,
        &[AgentStatus::Idle, AgentStatus::Running],
        Duration::from_secs(60),
    )
    .await?;
    assert_eq!(
        user.invoke_and_await_agent(
            &component,
            &agent_id,
            "read_own_oplog_result",
            data_value!()
        )
        .await?
        .into_typed::<Result<(), String>>()?,
        Ok(())
    );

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

// ============================================================================
// Processor installations from components of the environment
// ============================================================================

/// The processor installations of the agent type of a component, in list order.
fn processor_installations(
    component: &golem_common::model::component::ComponentDto,
    agent_type: &str,
) -> Vec<golem_common::model::component::InstalledPlugin> {
    component.metadata.agent_type_provision_configs[&AgentTypeName(agent_type.to_string())]
        .plugins
        .clone()
}

/// The count of invocations that the batches report for one agent.
fn invocations_of_agent(batches: &[BatchCallback], agent_id: &OwnedAgentId) -> usize {
    let agent = agent_id.agent_id.to_string();
    batches
        .iter()
        .filter(|batch| batch.source_worker_id == agent)
        .map(|batch| batch.invocations.len())
        .sum()
}

#[test]
#[tracing::instrument]
async fn oplog_processor_installed_from_environment_component_in_list_order(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;

    let (callback_url_audit, received_audit, _server_audit) = start_callback_server().await;
    let (callback_url_metrics, received_metrics, _server_metrics) = start_callback_server().await;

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
            BTreeMap::from([("callback-url".to_string(), callback_url_audit)]),
        )
        .with_processor_component(
            "Repository",
            "metrics",
            &processor.component_name,
            1,
            BTreeMap::from([("callback-url".to_string(), callback_url_metrics)]),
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
    wait_for_oplog_completions(
        &user,
        &worker_id,
        3,
        Duration::from_secs(120),
        &received_audit,
    )
    .await;
    let (audit, metrics) = wait_for_invocations_both(
        &received_audit,
        &received_metrics,
        3,
        Duration::from_secs(120),
    )
    .await;
    assert_function_names(&audit, &["agent-initialization", "add", "add"]);
    assert_function_names(&metrics, &["agent-initialization", "add", "add"]);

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

    let (callback_url, received, _server) = start_callback_server().await;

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
            BTreeMap::from([("callback-url".to_string(), callback_url)]),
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

    add(&stopped_key, "G1").await?;
    add(&running_key, "G1").await?;
    // Each agent: agent-initialization and one add.
    let wait_for_agent = |agent: &OwnedAgentId, count: usize| {
        let agent = agent.clone();
        let received = received.clone();
        async move {
            let start = tokio::time::Instant::now();
            while invocations_of_agent(&received.lock().unwrap(), &agent) < count {
                assert!(
                    start.elapsed() < Duration::from_secs(120),
                    "timed out waiting for {count} delivered invocations of {}",
                    agent.agent_id
                );
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    };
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
        invocations_of_agent(&received.lock().unwrap(), &stopped),
        2,
        "a deactivated processor receives nothing for its agent"
    );
    assert_eq!(invocations_of_agent(&received.lock().unwrap(), &running), 3);

    client
        .activate_plugin(&env.id.0, &stopped.agent_id.0, 0, None)
        .await?;
    add(&stopped_key, "G3").await?;
    add(&running_key, "G3").await?;
    wait_for_agent(&stopped, 3).await;
    wait_for_agent(&running, 4).await;
    let batches = received.lock().unwrap().clone();
    let delivered: Vec<_> = batches
        .iter()
        .filter(|batch| batch.source_worker_id == stopped.agent_id.to_string())
        .cloned()
        .collect();
    assert_unique_oplog_indices(&delivered);
    let running_delivered: Vec<_> = batches
        .iter()
        .filter(|batch| batch.source_worker_id == running.agent_id.to_string())
        .cloned()
        .collect();
    assert_eq!(
        extract_function_names(&running_delivered),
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
    for invocation in delivered.iter().flat_map(|batch| &batch.invocations) {
        let bucket = if invocation.oplog_index < deactivated_at {
            &mut before
        } else if invocation.oplog_index < activated_at {
            &mut during
        } else {
            &mut after
        };
        bucket.push(invocation.fn_name.as_str());
    }
    assert_eq!(before, ["agent-initialization", "add"]);
    assert!(
        during.is_empty(),
        "the inactive interval is not backfilled, got {during:?}"
    );
    assert_eq!(after, ["add"], "delivery resumes after the activation");

    Ok(())
}
