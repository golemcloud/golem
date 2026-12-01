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

use crate::Tracing;
use anyhow::{Context, anyhow};
use axum::Router;
use axum::extract::Query;
use axum::http::HeaderMap;
use axum::routing::{get, post};
use bytes::Bytes;
use futures_concurrency::future::Join;
use golem_api_grpc::proto::golem::worker::{LogEvent, log_event};
use golem_client::api::{AgentClient, AgentError, RegistryServiceClient};
use golem_client::model::WorkersMetadataRequest;
use golem_common::model::account::{AccountId, AccountRevision, AccountSetPlan};
use golem_common::model::agent::{
    AgentConfigEntryDto, AgentFileSystemNode, AgentFileSystemNodeKind, AgentMode, AgentTypeName,
    OwnedAgentId,
};
use golem_common::model::caller::{
    AccountAuthentication, AccountPrincipal, Caller, Principal, PublicCaller, PublicPrincipal,
};
use golem_common::model::component::{AgentFilePermissions, CanonicalFilePath};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::public_oplog_entry::AgentInvocationStartedParams;
use golem_common::model::oplog::{OplogIndex, OplogRange, PublicOplogEntry};
use golem_common::model::{
    AgentFilter, AgentId, AgentStatus, FilterComparator, IdempotencyKey, IdempotencyScope,
    InvocationRequestKey, PromiseId, ScanCursor, StringFilterComparator,
};
use golem_common::schema::schema_value::ResultValuePayload;
use golem_common::schema::{FromSchema, SchemaValue};
use golem_common::{agent_key, data_value};
use golem_service_base::storage::blob::BlobStorageNamespace;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended, WorkerLogEventStream, update_counts};
use golem_test_framework::model::IFSEntry;
use integration_tests::agents::{
    agent_type_id, create_agent_with, invoke_agent_by_id, invoke_and_await_agent_by_id,
    keyed_agent_id, try_create_agent,
};
use pretty_assertions::assert_eq;
use rand::seq::IteratorRandom;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::time::sleep;
use tracing::{Instrument, info};
use uuid::Uuid;

inherit_test_dep!(Tracing);
inherit_test_dep!(EnvBasedTestDependencies);

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn rest_exclusive_create_rejects_an_existing_agent(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;
    let name = agent_key!("Counter", "rest-exclusive-conflict");
    user.start_agent(&component.id, name.clone()).await?;
    for overrides in [
        HashMap::new(),
        HashMap::from([("OWNER".into(), "changed".into())]),
    ] {
        let error = try_create_agent(&user, &component, &name, true, overrides, vec![])
            .await?
            .expect_err("a keyed create cannot join an existing agent");
        match error {
            golem_client::Error::Item(AgentError::Error409(body)) => {
                assert_eq!(
                    body.code,
                    golem_common::base_model::api::error_code::AGENT_ALREADY_EXISTS
                );
            }
            other => anyhow::bail!("expected HTTP 409, got {other:?}"),
        }
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn rest_create_waits_for_promise_blocked_constructor(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    rest_create_constructor_probe(deps, false).await
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn rest_create_reports_constructor_rejection_and_keeps_failed_agent(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    rest_create_constructor_probe(deps, true).await
}

async fn rest_create_constructor_probe(
    deps: &EnvBasedTestDependencies,
    fail: bool,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;
    let name = if fail {
        "rest-constructor-rejection"
    } else {
        "rest-constructor-gate"
    };
    let parsed_id = agent_key!("ConstructorProbe", name, fail, true);
    let type_id = agent_type_id(&user, &component, &parsed_id.agent_type).await?;
    let child_id = keyed_agent_id(&component, type_id, &parsed_id)?;
    let create = try_create_agent(&user, &component, &parsed_id, true, HashMap::new(), vec![]);
    tokio::pin!(create);

    // Wait for storage before connecting; connecting to a missing agent can create it.
    let stored = async {
        loop {
            if user.get_worker_metadata_opt(&child_id).await?.is_some() {
                return Ok::<_, anyhow::Error>(());
            }
        }
    };
    tokio::select! {
        biased;
        response = &mut create => anyhow::bail!("create returned before its constructor gate: {response:?}"),
        result = stored => result?,
    }
    let mut output = tokio::select! {
        biased;
        response = &mut create => anyhow::bail!("create returned before its constructor gate: {response:?}"),
        stream = user.make_worker_log_event_stream(&child_id) => stream?,
    };
    let mut stdout = String::new();
    let promise_index = loop {
        tokio::select! {
            biased;
            response = &mut create => anyhow::bail!("create returned before promise completion: {response:?}"),
            event = output.message() => {
                let event = event?.ok_or_else(|| anyhow!("constructor output closed"))?;
                if let Some(log_event::Event::Stdout(inner)) = event.event {
                    stdout.push_str(&inner.message);
                    if let Some(index) = stdout.lines().find_map(|line| {
                        line.strip_prefix("constructor-probe:promise:")
                            .and_then(|index| index.parse::<u64>().ok())
                    }) {
                        break index;
                    }
                }
            }
        }
    };
    assert!(
        futures::poll!(create.as_mut()).is_pending(),
        "create returned while its constructor promise was unresolved"
    );
    user.complete_promise(
        &child_id.environment_id,
        &PromiseId {
            agent_id: child_id.agent_id,
            fingerprint: user.get_worker_metadata(&child_id).await?.fingerprint,
            oplog_idx: OplogIndex::from_u64(promise_index),
        },
        vec![],
    )
    .await?;

    let result = create.await?;
    if fail {
        match result.expect_err("the constructor rejected explicit create") {
            golem_client::Error::Item(AgentError::Error500(body)) => {
                assert_eq!(
                    body.code,
                    golem_common::base_model::api::error_code::INTERNAL_UNKNOWN
                );
                assert!(
                    body.error
                        .starts_with(&format!("Failed to create worker: {}: ", child_id.agent_id)),
                    "{body:?}"
                );
                assert!(
                    body.error
                        .contains(&format!("constructor-probe:rejected:{name}")),
                    "{body:?}"
                );
            }
            other => anyhow::bail!("expected a constructor rejection over HTTP 500, got {other:?}"),
        }
        user.wait_for_status(&child_id, AgentStatus::Failed, Duration::from_secs(30))
            .await?;
        let error = try_create_agent(&user, &component, &parsed_id, true, HashMap::new(), vec![])
            .await?
            .expect_err("failed explicit create must leave the incarnation stored");
        match error {
            golem_client::Error::Item(AgentError::Error409(body)) => assert_eq!(
                body.code,
                golem_common::base_model::api::error_code::AGENT_ALREADY_EXISTS
            ),
            other => anyhow::bail!("expected HTTP 409 for the failed incarnation, got {other:?}"),
        }
        assert_eq!(
            user.get_worker_metadata(&child_id).await?.status,
            AgentStatus::Failed
        );
    } else {
        assert_eq!(result?, child_id);
        let result = user
            .invoke_and_await_agent(&component, &parsed_id, "increment", data_value!())
            .await?;
        assert_eq!(result.into_return_value(), Some(SchemaValue::U32(1)));
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn remote_rpc_create_waits_for_constructor_and_reports_rejection(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::PublicAgentInvocation;

    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .unique()
        .store()
        .await?;

    let parent_type_id = agent_type_id(
        &user,
        &component,
        &AgentTypeName("ConstructorProbeParent".to_string()),
    )
    .await?;
    let child_type_id = agent_type_id(
        &user,
        &component,
        &AgentTypeName("ConstructorProbe".to_string()),
    )
    .await?;

    for fail in [false, true] {
        let block = !fail;
        let routing = deps.shard_manager().get_routing_table().await?;
        let (parent, child_name, child_id) = (0..10_000)
            .find_map(|index| {
                let parent = agent_key!(
                    "ConstructorProbeParent",
                    format!("remote-constructor-parent-{fail}-{index}")
                );
                let child_name = format!("remote-constructor-child-{fail}-{index}");
                let child = agent_key!("ConstructorProbe", child_name.clone(), fail, block);
                let parent_id = keyed_agent_id(&component, parent_type_id, &parent).ok()?;
                let child_id = keyed_agent_id(&component, child_type_id, &child).ok()?;
                (routing.lookup(&parent_id.agent_id)? != routing.lookup(&child_id.agent_id)?)
                    .then_some((parent, child_name, child_id))
            })
            .ok_or_else(|| anyhow!("no constructor caller and child on different executors"))?;
        let parent_id = user.start_agent(&component.id, parent.clone()).await?;
        let parent_metadata = user.get_worker_metadata(&parent_id).await?;
        let invocation_key = IdempotencyKey::fresh();
        let call = user.invoke_and_await_agent_with_key(
            &component,
            &parent,
            &invocation_key,
            "create_child",
            data_value!(child_name.clone(), fail, block),
        );
        tokio::pin!(call);

        if block {
            // Connecting must not create the child on behalf of the RPC caller.
            let stored = async {
                loop {
                    if user.get_worker_metadata_opt(&child_id).await?.is_some() {
                        return Ok::<_, anyhow::Error>(());
                    }
                }
            };
            tokio::select! {
                biased;
                response = &mut call => anyhow::bail!("parent returned before its child constructor gate: {response:?}"),
                result = stored => result?,
            }
            let mut output = tokio::select! {
                biased;
                response = &mut call => anyhow::bail!("parent returned before its child constructor gate: {response:?}"),
                stream = user.make_worker_log_event_stream(&child_id) => stream?,
            };
            let mut stdout = String::new();
            let promise_index = loop {
                tokio::select! {
                    biased;
                    response = &mut call => anyhow::bail!("parent returned before child promise completion: {response:?}"),
                    event = output.message() => {
                        let event = event?.ok_or_else(|| anyhow!("child constructor output closed"))?;
                        if let Some(log_event::Event::Stdout(inner)) = event.event {
                            stdout.push_str(&inner.message);
                            if let Some(index) = stdout.lines().find_map(|line| {
                                line.strip_prefix("constructor-probe:promise:")
                                    .and_then(|index| index.parse::<u64>().ok())
                            }) {
                                break index;
                            }
                        }
                    }
                }
            };
            assert!(
                futures::poll!(call.as_mut()).is_pending(),
                "parent returned while its child constructor promise was unresolved"
            );
            user.complete_promise(
                &child_id.environment_id,
                &PromiseId {
                    agent_id: child_id.agent_id,
                    fingerprint: user.get_worker_metadata(&child_id).await?.fingerprint,
                    oplog_idx: OplogIndex::from_u64(promise_index),
                },
                vec![],
            )
            .await?;
        }

        let result = call.await;
        if fail {
            let error = result.expect_err("RPC create must report rejection before a child method");
            let body =
                match error.downcast_ref::<golem_client::Error<golem_client::api::AgentError>>() {
                    Some(golem_client::Error::Item(golem_client::api::AgentError::Error500(
                        body,
                    ))) => body,
                    _ => anyhow::bail!(
                        "expected a failed parent invocation over HTTP 500, got {error:?}"
                    ),
                };
            let failure = body
                .worker_error
                .as_ref()
                .ok_or_else(|| anyhow!("parent failure lost its worker error: {body:?}"))?;
            let error = format!("{}\n{}", failure.cause, failure.stderr);
            let child_display = child_id.agent_id.to_string();
            assert!(
                error.contains(&child_display)
                    || error.contains(&child_display.escape_debug().to_string()),
                "{error}"
            );
            assert!(
                error.contains(&format!("constructor-probe:rejected:{child_name}")),
                "{error}"
            );
            user.wait_for_status(&child_id, AgentStatus::Failed, Duration::from_secs(30))
                .await?;
        } else {
            assert_eq!(
                result?.into_return_value(),
                Some(SchemaValue::String(child_id.agent_id.to_string()))
            );
        }

        let routing = deps.shard_manager().get_routing_table().await?;
        let parent_owner = routing
            .lookup(&parent_id.agent_id)
            .ok_or_else(|| anyhow!("parent has no routing owner"))?;
        let child_owner = routing
            .lookup(&child_id.agent_id)
            .ok_or_else(|| anyhow!("child has no routing owner"))?;
        assert_ne!(parent_owner, child_owner, "RPC must cross executors");
        let metadata = user.get_worker_metadata(&child_id).await?;
        assert_eq!(metadata.created_by, parent_metadata.created_by);
        assert_eq!(metadata.environment_id, parent_metadata.environment_id);
        assert_eq!(metadata.component_revision, component.revision);

        let history = user.get_oplog(&child_id, OplogIndex::INITIAL).await?;
        let mut started = Vec::new();
        let mut pending = Vec::new();
        for entry in &history {
            let (invocation, keys) = match &entry.entry {
                PublicOplogEntry::AgentInvocationStarted(start) => {
                    (&start.invocation, &mut started)
                }
                PublicOplogEntry::PendingAgentInvocation(waiting) => {
                    (&waiting.invocation, &mut pending)
                }
                _ => continue,
            };
            match invocation {
                PublicAgentInvocation::AgentInitialization(init) => keys.push(init.invocation_id),
                other => anyhow::bail!("child must execute only its constructor: {other:?}"),
            }
        }
        assert_eq!(started.len(), 1, "the child must run its constructor once");
        assert_eq!(pending, started);
        let parent_invocation_id = InvocationRequestKey::external(
            Some(rest_idempotency_scope(*user.account_id())),
            Some(&invocation_key),
        )
        .finalize(
            parent_id.agent_id,
            parent_metadata.fingerprint,
            "create_child",
        )
        .id();
        let parent_history = user.get_oplog(&parent_id, OplogIndex::INITIAL).await?;
        assert_eq!(
            parent_history.iter().filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationStarted(start)
                    if matches!(&start.invocation, PublicAgentInvocation::AgentMethodInvocation(method)
                        if method.invocation_id == parent_invocation_id && method.method_name == "create_child")
            )).count(),
            1
        );
    }
    Ok(())
}

/// The caller scope of the idempotency keys that an account sends through REST: the scope of
/// the account's pair, which is the pair of the original caller of such a request.
fn rest_idempotency_scope(account_id: AccountId) -> IdempotencyScope {
    IdempotencyScope::of(&Caller::entry(Principal::Account(AccountPrincipal {
        issuer: golem_test_framework::components::TEST_GOLEM_ISSUER.to_string(),
        account_id,
        authentication: AccountAuthentication::ApiToken,
    })))
    .expect("an account has a pair")
}

/// A REST invocation authenticated with an account token reaches the agent as that account, in
/// both roles and without tokens: the caller's pair is the Golem issuer and `account:<id>`.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn rest_invoke_gives_the_account_pair(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "golem_it_agent_sdk_rust_release")
        .name("golem-it:agent-sdk-rust")
        .store()
        .await?;
    let agent_id = agent_key!("InvocationContextProbe", "rest-principal-1");
    user.start_agent(&component.id, agent_id.clone()).await?;

    let result = user
        .invoke_and_await_agent(&component, &agent_id, "caller_summary", data_value!())
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;

    let account = format!(
        "account (\"{}\",\"account:{}\")",
        golem_test_framework::components::TEST_GOLEM_ISSUER,
        user.account_id.0.hyphenated()
    );
    assert_eq!(
        result,
        SchemaValue::String(format!("original={account} immediate={account} tokens=0"))
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn dynamic_worker_creation(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "golem_it_host_api_tests_release")
        .name("golem-it:host-api-tests")
        .store()
        .await?;
    let agent_id = agent_key!("Environment", "dynamic-worker-creation-1");
    let owned_agent_id = user.start_agent(&component.id, agent_id.clone()).await?;

    let args = user
        .invoke_and_await_agent(&component, &agent_id, "get_arguments", data_value!())
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;

    let env = user
        .invoke_and_await_agent(&component, &agent_id, "get_environment", data_value!())
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;

    let agent_key = agent_id.to_string();
    assert_eq!(
        args,
        SchemaValue::Result(ResultValuePayload::Ok {
            value: Some(Box::new(SchemaValue::List { elements: vec![] }))
        })
    );
    assert_eq!(
        env,
        SchemaValue::Result(ResultValuePayload::Ok {
            value: Some(Box::new(SchemaValue::List {
                elements: vec![
                    SchemaValue::Tuple {
                        elements: vec![
                            SchemaValue::String("GOLEM_AGENT_ID".to_string()),
                            SchemaValue::String(owned_agent_id.agent_id.to_string())
                        ]
                    },
                    SchemaValue::Tuple {
                        elements: vec![
                            SchemaValue::String("GOLEM_AGENT_KEY".to_string()),
                            SchemaValue::String(agent_key)
                        ]
                    },
                    SchemaValue::Tuple {
                        elements: vec![
                            SchemaValue::String("GOLEM_COMPONENT_REVISION".to_string()),
                            SchemaValue::String("0".to_string())
                        ]
                    },
                    SchemaValue::Tuple {
                        elements: vec![
                            SchemaValue::String("GOLEM_AGENT_TYPE".to_string()),
                            SchemaValue::String("Environment".to_string()),
                        ]
                    }
                ]
            }))
        })
    );

    Ok(())
}

#[tracing::instrument]
pub(crate) async fn counter_resource_test_1(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    if std::env::var("GOLEM_TEST_GATEWAY_SESSION_STORAGE").as_deref() == Ok("sqlite") {
        let data_dir = match deps.rdb().info() {
            golem_test_framework::components::rdb::DbInfo::Sqlite(path) => path,
            _ => deps.temp_directory().join("worker-service"),
        };
        let database = data_dir.join("gateway-sessions.db");
        let sessions = sqlx::SqlitePool::connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&database)
                .create_if_missing(false)
                .read_only(true),
        )
        .await?;
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name IN ('oidc_session', 'mcp_session') ORDER BY name",
        )
        .fetch_all(&sessions)
        .await?;
        assert_eq!(tables, vec!["mcp_session", "oidc_session"]);
        sessions.close().await;
    }

    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    // A unique custom section prevents a cache hit from hiding the compiler's write.
    let fixture = deps.temp_directory().join(format!("counter-{}", env.id));
    let mut wasm = tokio::fs::read(
        deps.component_directory()
            .join("golem_it_agent_rpc_rust_release.wasm"),
    )
    .await?;
    wasm.extend_from_slice(&[0, 18, 1, b'x']);
    wasm.extend_from_slice(Uuid::new_v4().as_bytes());
    tokio::fs::write(fixture.with_extension("wasm"), wasm).await?;
    let component = user
        .component(&env.id, fixture.to_str().context("fixture path")?)
        .name("golem-it:agent-rpc-rust")
        .unique()
        .store()
        .await?;

    const ARTIFACT_TIMEOUT: Duration = Duration::from_secs(90);
    let compiled_path = PathBuf::from(component.wasm_hash.to_string());
    let blob_storage = deps.blob_storage();
    tokio::time::timeout(ARTIFACT_TIMEOUT, async {
        loop {
            let artifacts = blob_storage
                .list_blobs_below(
                    "settings-test",
                    "compiler-write",
                    BlobStorageNamespace::CompilationCache,
                    &compiled_path,
                )
                .await?;
            if !artifacts.is_empty() && artifacts.iter().all(|blob| blob.size > 0) {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .with_context(|| {
        format!(
            "compiler did not write a nonempty artifact for {} to the selected blob root",
            component.wasm_hash
        )
    })??;

    let parsed_agent_id = agent_key!("RpcCounter", "counter1");
    let agent_id = user
        .start_agent(&component.id, parsed_agent_id.clone())
        .await?;
    user.log_output(&agent_id).await?;

    user.invoke_and_await_agent(&component, &parsed_agent_id, "inc_by", data_value!(5u64))
        .await?;

    let result = user
        .invoke_and_await_agent(&component, &parsed_agent_id, "get_value", data_value!())
        .await?;

    let result_value = result.into_return_value().expect("Expected a return value");

    assert_eq!(result_value, SchemaValue::U64(5));

    user.check_oplog_is_queryable(&agent_id).await?;

    // A malformed read emits an ERROR with the native filter and does not change agent state.
    futures::future::try_join_all(deps.worker_executor_cluster().to_vec().into_iter().map(
        |executor| async move {
            use golem_api_grpc::proto::golem::workerexecutor::v1::{
                GetAgentMetadataRequest, get_agent_metadata_response,
                worker_executor_client::WorkerExecutorClient,
            };
            let mut client = WorkerExecutorClient::connect(format!(
                "http://{}:{}",
                executor.grpc_host(),
                executor.grpc_port()
            ))
            .await?;
            let response = client
                .get_agent_metadata(GetAgentMetadataRequest::default())
                .await?
                .into_inner();
            assert!(matches!(
                response.result,
                Some(get_agent_metadata_response::Result::Failure(_))
            ));
            Ok::<(), anyhow::Error>(())
        },
    ))
    .await?;

    let log_paths = std::fs::read_dir(deps.temp_directory().join("executor-logs"))?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(log_paths.len(), deps.worker_executor_cluster().size());
    log_paths
        .into_iter()
        .try_for_each(|path| -> anyhow::Result<()> {
            let contents = std::fs::read_to_string(&path)?;
            let record = contents
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .find(|record| {
                    record
                        .pointer("/fields/message")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|message| message == "API request failed")
                        && record
                            .pointer("/fields/error")
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|error| error.contains("agent_id not found"))
                })
                .ok_or_else(|| anyhow!("executor did not write nested JSON fields at {path:?}"))?;
            assert!(
                record.get("message").is_none(),
                "executor flattened event fields"
            );
            assert!(
                record
                    .get("filename")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|file| {
                        std::path::Path::new(file)
                            .ends_with(std::path::Path::new("src").join("metrics.rs"))
                    }),
                "executor omitted the source filename"
            );
            assert!(
                record
                    .get("line_number")
                    .and_then(serde_json::Value::as_u64)
                    .is_some_and(|line| line > 0),
                "executor omitted the source line"
            );
            Ok(())
        })?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn counter_resource_test_1_json(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "golem_it_agent_rpc_rust_release")
        .name("golem-it:agent-rpc-rust")
        .unique()
        .store()
        .await?;

    let parsed_agent_id = agent_key!("RpcCounter", "counter1j");
    let agent_id = user
        .start_agent(&component.id, parsed_agent_id.clone())
        .await?;
    user.log_output(&agent_id).await?;

    user.invoke_and_await_agent(&component, &parsed_agent_id, "inc_by", data_value!(5u64))
        .await?;

    let result = user
        .invoke_and_await_agent(&component, &parsed_agent_id, "get_value", data_value!())
        .await?;

    let result_value = result.into_return_value().expect("Expected a return value");

    assert_eq!(result_value, SchemaValue::U64(5));

    user.check_oplog_is_queryable(&agent_id).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn shopping_cart_example(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .unique()
        .store()
        .await?;
    let repo_id = agent_key!("Repository", "shopping-cart-1");
    let agent_id = user.start_agent(&component.id, repo_id.clone()).await?;
    user.log_output(&agent_id).await?;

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

    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1002", "Mud Golem"),
    )
    .await?;

    let contents = user
        .invoke_and_await_agent(&component, &repo_id, "list", data_value!())
        .await?;

    let contents_value = contents
        .into_return_value()
        .expect("Expected a single return value");

    assert_eq!(
        contents_value,
        SchemaValue::List {
            elements: vec![
                SchemaValue::Record {
                    fields: vec![
                        SchemaValue::String("G1000".to_string()),
                        SchemaValue::String("Golem T-Shirt M".to_string()),
                        SchemaValue::U64(1),
                    ]
                },
                SchemaValue::Record {
                    fields: vec![
                        SchemaValue::String("G1001".to_string()),
                        SchemaValue::String("Golem Cloud Subscription 1y".to_string()),
                        SchemaValue::U64(1),
                    ]
                },
                SchemaValue::Record {
                    fields: vec![
                        SchemaValue::String("G1002".to_string()),
                        SchemaValue::String("Mud Golem".to_string()),
                        SchemaValue::U64(2),
                    ]
                },
            ]
        }
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn rust_rpc_with_payload(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, "golem_it_agent_rpc_rust_release")
        .name("golem-it:agent-rpc-rust")
        .store()
        .await?;

    let parent_agent_id = agent_key!("RustParent", "rust_rpc_with_payload");
    let parent = user
        .start_agent(&component.id, parent_agent_id.clone())
        .await?;

    user.log_output(&parent).await?;

    let spawn_result = user
        .invoke_and_await_agent(
            &component,
            &parent_agent_id,
            "spawn_child",
            data_value!("hello world"),
        )
        .await?;

    let uuid_as_value = spawn_result
        .into_return_value()
        .expect("Expected a single return value");

    let uuid = <uuid::Uuid as FromSchema>::from_value(&uuid_as_value).expect("UUID expected");

    let child_agent_id = agent_key!("RustChild", uuid);

    let get_result = user
        .invoke_and_await_agent(&component, &child_agent_id, "get", data_value!())
        .await?;

    let option_payload_as_value = get_result
        .into_return_value()
        .expect("Expected a single return value");

    user.check_oplog_is_queryable(&parent).await?;

    assert_eq!(
        option_payload_as_value,
        SchemaValue::Option {
            inner: Some(Box::new(SchemaValue::Record {
                fields: vec![
                    SchemaValue::String("hello world".to_string()),
                    uuid_as_value.clone(),
                    SchemaValue::Enum { case: 0 }
                ]
            }))
        }
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn get_workers(deps: &EnvBasedTestDependencies, _tracing: &Tracing) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;

    let workers_count = 150;
    let repository = AgentTypeName("Repository".to_string());
    let mut agent_ids = HashSet::new();
    let mut agent_map: Vec<(AgentId, golem_common::model::agent::ParsedAgentKey)> = Vec::new();

    for i in 0..workers_count {
        let aid = agent_key!("Repository", format!("gw{i}"));
        let agent_id = user.start_agent(&component.id, aid.clone()).await?.agent_id;
        agent_ids.insert(agent_id);
        agent_map.push((agent_id, aid));
    }

    let check_indices: Vec<usize> =
        (0..workers_count).choose_multiple(&mut rand::rng(), workers_count / 10);

    for &idx in &check_indices {
        let (ref agent_id, ref aid) = agent_map[idx];

        user.invoke_and_await_agent(&component, aid, "list", data_value!())
            .await?;

        let (cursor, values) = user
            .get_workers_metadata(
                &component.environment_id,
                &repository,
                Some(
                    AgentFilter::new_key(StringFilterComparator::Equal, aid.to_string()).and(
                        AgentFilter::new_status(FilterComparator::Equal, AgentStatus::Idle).or(
                            AgentFilter::new_status(FilterComparator::Equal, AgentStatus::Running),
                        ),
                    ),
                ),
                ScanCursor::default(),
                20,
                true,
            )
            .await?;

        assert_eq!(values.len(), 1);
        assert!(cursor.is_none());

        let ids: HashSet<AgentId> = values.into_iter().map(|v| v.agent_id).collect();

        assert!(ids.contains(agent_id));
    }

    let mut found_agent_ids = HashSet::new();
    let mut cursor = Some(ScanCursor::default());

    let count = workers_count / 5;

    let filter = Some(AgentFilter::new_key(
        StringFilterComparator::Like,
        "Repository(\"gw".to_string(),
    ));
    while found_agent_ids.len() < workers_count && cursor.is_some() {
        let (cursor1, values1) = user
            .get_workers_metadata(
                &component.environment_id,
                &repository,
                filter.clone(),
                cursor.unwrap(),
                count as u64,
                true,
            )
            .await?;

        assert!(!values1.is_empty()); // Each page should contain at least one element, but it is not guaranteed that it has count elements

        let ids: HashSet<AgentId> = values1.into_iter().map(|v| v.agent_id).collect();
        found_agent_ids.extend(ids);

        cursor = cursor1;
    }

    assert!(found_agent_ids.eq(&agent_ids));

    if let Some(cursor) = cursor {
        let (_, values) = user
            .get_workers_metadata(
                &component.environment_id,
                &repository,
                filter,
                cursor,
                workers_count as u64,
                true,
            )
            .await?;
        assert_eq!(values.len(), 0);
    }

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn invalid_worker_enumeration_requests_return_http_400(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    fn assert_validation_error(error: golem_client::Error<AgentError>) {
        match error {
            golem_client::Error::Item(AgentError::Error400(body)) => {
                assert_eq!(
                    body.code,
                    golem_common::base_model::api::error_code::VALIDATION_ERROR
                );
                assert_eq!(body.errors.len(), 1);
            }
            other => panic!("expected HTTP 400 validation error, got {other:?}"),
        }
    }

    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters-invalid-listing")
        .store()
        .await?;
    let client = user
        .deps
        .worker_service()
        .agent_http_client(&user.token)
        .await;
    let agent_type = "Counter";
    let running_filter = AgentFilter::new_status(FilterComparator::Equal, AgentStatus::Running);
    let get_filter = ["status = Running".to_string()];
    let invalid_counts = [0, i64::MAX as u64 + 1];

    assert_validation_error(
        client
            .get_agents_metadata(
                &component.environment_id.0,
                agent_type,
                None,
                Some(&get_filter),
                Some("not-a-valid-cursor"),
                Some(1),
                Some(false),
            )
            .await
            .unwrap_err(),
    );
    assert_validation_error(
        client
            .find_agents_metadata(
                &component.environment_id.0,
                agent_type,
                None,
                &WorkersMetadataRequest {
                    filter: Some(running_filter.clone()),
                    cursor: Some(ScanCursor::new("not-a-valid-cursor".to_string())),
                    count: Some(1),
                    precise: Some(false),
                    page_scan: None,
                },
            )
            .await
            .unwrap_err(),
    );

    for count in invalid_counts {
        assert_validation_error(
            client
                .get_agents_metadata(
                    &component.environment_id.0,
                    agent_type,
                    None,
                    Some(&get_filter),
                    None,
                    Some(count),
                    Some(false),
                )
                .await
                .unwrap_err(),
        );
        assert_validation_error(
            client
                .find_agents_metadata(
                    &component.environment_id.0,
                    agent_type,
                    None,
                    &WorkersMetadataRequest {
                        filter: Some(running_filter.clone()),
                        cursor: None,
                        count: Some(count),
                        precise: Some(false),
                        page_scan: None,
                    },
                )
                .await
                .unwrap_err(),
        );
    }

    Ok(())
}

/// Lists every agent of the agent types that matches the filter, following the cursors of
/// each agent type's listing.
async fn list_all_agents(
    user: &impl TestDsl,
    environment_id: &EnvironmentId,
    agent_types: &[AgentTypeName],
    filter: &AgentFilter,
    count: u64,
) -> anyhow::Result<Vec<OwnedAgentId>> {
    let mut listed = Vec::new();
    for agent_type in agent_types {
        let mut cursor = ScanCursor::default();
        loop {
            let (next_cursor, values) = user
                .get_workers_metadata(
                    environment_id,
                    agent_type,
                    Some(filter.clone()),
                    cursor,
                    count,
                    true,
                )
                .await?;
            assert!(
                values.len() as u64 <= count,
                "a page has {} agents, more than its count of {count}",
                values.len()
            );
            listed.extend(
                values
                    .into_iter()
                    .map(|metadata| OwnedAgentId::new(*environment_id, &metadata.agent_id)),
            );
            match next_cursor {
                Some(next_cursor) => cursor = next_cursor,
                None => break,
            }
        }
    }
    Ok(listed)
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn get_running_workers(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "golem_it_http_tests_release")
        .name("golem-it:http-tests")
        .unique()
        .store()
        .await?;

    let environment_id = component.environment_id;
    let polling_agent_ids: Arc<Mutex<HashSet<OwnedAgentId>>> = Arc::new(Mutex::new(HashSet::new()));
    let polling_agent_ids_clone = polling_agent_ids.clone();

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let host_http_port = listener.local_addr().unwrap().port();

    let response = Arc::new(Mutex::new("running".to_string()));
    let response_clone = response.clone();

    // Ephemeral agents stay running while their request to `/hang` waits for the release.
    let hang_requests = Arc::new(AtomicU64::new(0));
    let hang_requests_clone = hang_requests.clone();
    let (release_hang, hang_released) = tokio::sync::watch::channel(false);

    let http_server = tokio::spawn(async move {
        let route = Router::new()
            .route(
                "/hang",
                get(move || {
                    let mut hang_released = hang_released.clone();
                    hang_requests_clone.fetch_add(1, Ordering::SeqCst);
                    async move {
                        let _ = hang_released.wait_for(|released| *released).await;
                        "released"
                    }
                }),
            )
            .route(
                "/poll",
                get(move |query: Query<HashMap<String, String>>| {
                    async move {
                        let agent_id = query.get("agent_id");
                        info!(
                            "Poll request received: agent_id={agent_id:?}, all_keys={:?}",
                            query.0.keys().collect::<Vec<_>>()
                        );
                        if let Some(agent_id) = agent_id {
                            let agent_id = OwnedAgentId::new(
                                environment_id,
                                &AgentId(agent_id.parse::<Uuid>().unwrap()),
                            );
                            let mut ids = polling_agent_ids_clone.lock().unwrap();
                            ids.insert(agent_id.clone());
                            info!(
                                "Registered polling agent: {agent_id:?}, total: {}",
                                ids.len()
                            );
                        }
                        response_clone.lock().unwrap().clone()
                    }
                    .in_current_span()
                }),
            );

        axum::serve(listener, route).await.unwrap();
    });

    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let workers_count = 15;
    let polling_type = AgentTypeName("HttpClient2".to_string());
    let ephemeral_type = AgentTypeName("EphemeralHttpClient4".to_string());
    let mut workers: Vec<OwnedAgentId> = Vec::new();

    for _i in 0..workers_count {
        let agent_id = create_agent_with(
            &user,
            &component,
            &agent_key!("HttpClient2"),
            env.clone(),
            Vec::new(),
        )
        .await?;

        workers.push(agent_id);
    }

    let agent_ids: HashSet<OwnedAgentId> = workers.iter().cloned().collect();

    for agent_id in &workers {
        invoke_agent_by_id(
            &user,
            &polling_type,
            agent_id,
            "start_polling",
            data_value!("stop"),
        )
        .await?;

        user.wait_for_status(agent_id, AgentStatus::Running, Duration::from_secs(10))
            .await?;
    }

    let start = tokio::time::Instant::now();
    let polling_deadline = Duration::from_secs(60);
    loop {
        let ids = polling_agent_ids.lock().unwrap().clone();

        if agent_ids.eq(&ids) {
            info!("All the spawned workers have polled the server at least once.");
            break;
        }
        if start.elapsed() > polling_deadline {
            let missing: Vec<_> = agent_ids.difference(&ids).collect();
            return Err(anyhow!(
                "Timed out waiting for all spawned workers to poll. Only {}/{} polled. Missing: {:?}",
                ids.len(),
                workers_count,
                missing
            ));
        }

        sleep(Duration::from_secs(1)).await;
    }

    let ephemeral_count = 3;
    let hang_url = format!("http://localhost:{host_http_port}/hang");
    let ephemeral_type_id = agent_type_id(&user, &component, &ephemeral_type).await?;
    let mut ephemeral_ids = HashSet::new();
    for _ in 0..ephemeral_count {
        let name = agent_key!("EphemeralHttpClient4");
        let key = IdempotencyKey::fresh();
        let owner_key = InvocationRequestKey::external(
            Some(rest_idempotency_scope(*user.account_id())),
            Some(&key),
        )
        .owner_key("get_for_quota_wait");
        ephemeral_ids.insert(OwnedAgentId::new(
            environment_id,
            &AgentId::ephemeral_invocation(environment_id, ephemeral_type_id, &owner_key),
        ));
        user.invoke_agent_with_key(
            &component,
            &name,
            &key,
            "get_for_quota_wait",
            data_value!(hang_url.clone()),
        )
        .await?;
    }
    let start = tokio::time::Instant::now();
    while hang_requests.load(Ordering::SeqCst) < ephemeral_count {
        if start.elapsed() > polling_deadline {
            return Err(anyhow!(
                "Timed out waiting for the ephemeral agents' requests. Only {}/{ephemeral_count} arrived",
                hang_requests.load(Ordering::SeqCst)
            ));
        }
        sleep(Duration::from_millis(100)).await;
    }

    // Testing looking for a single worker - with retry for eventual consistency
    info!("Phase 1: Looking for a single worker by ID");
    let single_agent_id = agent_ids.iter().next().unwrap().agent_id;
    let start = tokio::time::Instant::now();
    let enum_deadline = Duration::from_secs(30);
    let single_result = loop {
        let mut cursor = ScanCursor::default();
        let mut enum_results = Vec::new();
        loop {
            let (next_cursor, values) = user
                .get_workers_metadata(
                    &environment_id,
                    &polling_type,
                    Some(AgentFilter::new_id(
                        FilterComparator::Equal,
                        single_agent_id,
                    )),
                    cursor,
                    1,
                    true,
                )
                .await?;
            enum_results.extend(values);
            if let Some(next_cursor) = next_cursor {
                cursor = next_cursor;
            } else {
                break;
            }
        }
        if enum_results.len() == 1 {
            break enum_results;
        }
        if start.elapsed() > enum_deadline {
            return Err(anyhow!(
                "Timed out waiting for single worker enumeration. Got {} results, expected 1",
                enum_results.len()
            ));
        }
        sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(single_result.len(), 1);
    info!(
        "Phase 1 complete: found single worker in {:?}",
        start.elapsed()
    );

    // Testing looking for all the workers - with retry for eventual consistency
    info!("Phase 2: Looking for all {workers_count} workers");
    let start = tokio::time::Instant::now();
    loop {
        let mut cursor = ScanCursor::default();
        let mut enum_results = Vec::new();
        loop {
            let (next_cursor, values) = user
                .get_workers_metadata(
                    &environment_id,
                    &polling_type,
                    None,
                    cursor,
                    workers_count,
                    true,
                )
                .await?;
            enum_results.extend(values);
            if let Some(next_cursor) = next_cursor {
                cursor = next_cursor;
            } else {
                break;
            }
        }
        let returned: HashSet<_> = enum_results
            .iter()
            .map(|m| OwnedAgentId::new(environment_id, &m.agent_id))
            .collect();
        if agent_ids.is_subset(&returned) {
            break;
        }
        if start.elapsed() > enum_deadline {
            let missing: Vec<_> = agent_ids.difference(&returned).collect();
            return Err(anyhow!(
                "Timed out waiting for all workers to be enumerated. Got {}/{}, missing: {:?}",
                returned.len(),
                workers_count,
                missing
            ));
        }
        sleep(Duration::from_millis(200)).await;
    }
    info!(
        "Phase 2 complete: found all workers in {:?}",
        start.elapsed()
    );

    // A `status == Running` filter without a cursor first asks the executors for their running
    // agents. A count of 100 fits every match, so that answer is the whole listing. A count of 2
    // does not, so the listing pages through the full enumeration. Both must list the same
    // agents, with the same default of durable agents only when the filter names no mode.
    info!("Phase 3: Looking for running workers");
    let running = || AgentFilter::new_status(FilterComparator::Equal, AgentStatus::Running);
    let mode = |mode| AgentFilter::new_mode(FilterComparator::Equal, mode);
    let all_ids: HashSet<OwnedAgentId> = agent_ids.union(&ephemeral_ids).cloned().collect();
    let agent_types = [polling_type.clone(), ephemeral_type.clone()];
    let cases = [
        ("no mode", running(), &agent_ids),
        (
            "durable",
            running().and(mode(AgentMode::Durable)),
            &agent_ids,
        ),
        (
            "ephemeral",
            running().and(mode(AgentMode::Ephemeral)),
            &ephemeral_ids,
        ),
        (
            "both modes",
            running().and(mode(AgentMode::Durable).or(mode(AgentMode::Ephemeral))),
            &all_ids,
        ),
    ];
    for (label, filter, expected) in cases {
        for count in [100, 2] {
            let start = tokio::time::Instant::now();
            loop {
                let listed =
                    list_all_agents(&user, &environment_id, &agent_types, &filter, count).await?;
                let listed_set: HashSet<OwnedAgentId> = listed.iter().cloned().collect();
                assert_eq!(
                    listed.len(),
                    listed_set.len(),
                    "{label}, count {count}: an agent is listed twice"
                );
                if &listed_set == expected {
                    break;
                }
                if start.elapsed() > enum_deadline {
                    return Err(anyhow!(
                        "{label}, count {count}: missing {:?}, unexpected {:?}",
                        expected.difference(&listed_set).collect::<Vec<_>>(),
                        listed_set.difference(expected).collect::<Vec<_>>()
                    ));
                }
                sleep(Duration::from_millis(200)).await;
            }
        }
    }
    info!("Phase 3 complete: listed the running workers through both paths");

    info!("Phase 4: Sending stop signal to workers");
    release_hang.send(true)?;
    *response.lock().unwrap() = "stop".to_string();

    // Wait for all workers to become Idle in parallel with a generous timeout
    info!(
        "Phase 5: Waiting for all {} workers to become Idle",
        agent_ids.len()
    );
    let idle_start = tokio::time::Instant::now();
    let idle_futs: Vec<_> = agent_ids
        .iter()
        .map(|agent_id| user.wait_for_status(agent_id, AgentStatus::Idle, Duration::from_secs(30)))
        .collect();
    let idle_results = idle_futs.join().await;
    for result in &idle_results {
        result
            .as_ref()
            .map_err(|e| anyhow!("Worker failed to become Idle: {e}"))?;
    }
    info!(
        "Phase 5 complete: all workers idle in {:?}",
        idle_start.elapsed()
    );

    // Delete workers after all are idle
    info!("Phase 6: Deleting {} workers", agent_ids.len());
    for agent_id in &agent_ids {
        user.delete_worker(agent_id).await?;
    }
    info!("Phase 6 complete: all workers deleted");

    http_server.abort();
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout(300000)]
async fn auto_update_on_idle(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "it_agent_update_v1_release")
        .name("it:agent-update")
        .unique()
        .store()
        .await?;
    let parsed_agent_id = agent_key!("UpdateTest");
    let agent_id = user
        .start_agent(&component.id, parsed_agent_id.clone())
        .await?;
    user.log_output(&agent_id).await?;

    let updated_component = user
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;

    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    user.auto_update_worker(&agent_id, updated_component.revision, false)
        .await?;

    let result = user
        .invoke_and_await_agent(&component, &parsed_agent_id, "f2", data_value!())
        .await?;

    info!("result: {result:?}");
    let metadata = user.get_worker_metadata(&agent_id).await?;

    // Expectation: the worker has no history so the update succeeds and then calling f2 returns
    // the current state which is 0
    assert_eq!(result.into_return_value(), Some(SchemaValue::U64(0)));
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(update_counts(&metadata), (0, 1, 0));
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout(300000)]
async fn auto_update_on_idle_via_host_function(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "it_agent_update_v1_release")
        .name("it:agent-update")
        .unique()
        .store()
        .await?;
    let parsed_agent_id = agent_key!("UpdateTest");
    let agent_id = user
        .start_agent(&component.id, parsed_agent_id.clone())
        .await?;
    user.log_output(&agent_id).await?;

    let updated_component = user
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;

    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    let host_api_component = user
        .component(&env.id, "golem_it_host_api_tests_release")
        .name("golem-it:host-api-tests")
        .store()
        .await?;
    let host_api_agent_id = agent_key!("GolemHostApi", "updater-1");
    let updater = user
        .start_agent(&host_api_component.id, host_api_agent_id.clone())
        .await?;

    user.invoke_and_await_agent(&host_api_component, &host_api_agent_id, "update_worker", {
        use golem_common::schema::{
            SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue, build_input_record,
        };
        fn ph(value: SchemaValue) -> TypedSchemaValue {
            TypedSchemaValue::new(
                SchemaGraph {
                    defs: vec![],
                    root: SchemaType::bool(),
                },
                value,
            )
        }
        build_input_record(vec![
            ph(SchemaValue::Record {
                fields: vec![SchemaValue::Uuid(agent_id.agent_id.0)],
            }),
            ph(SchemaValue::U64(updated_component.revision.into())),
            ph(SchemaValue::Enum { case: 0 }),
        ])
        .expect("data_value")
    })
    .await?
    .into_return_value();

    let result = user
        .invoke_and_await_agent(&component, &parsed_agent_id, "f2", data_value!())
        .await?;

    let metadata = user.get_worker_metadata(&agent_id).await?;

    // Expectation: the worker has no history so the update succeeds and then calling f2 returns
    // the current state which is 0
    assert_eq!(result.into_return_value(), Some(SchemaValue::U64(0)));
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(update_counts(&metadata), (0, 1, 0));

    // The update has the caller of every call that an agent makes. The account that called the
    // updating agent is the original requester, and the updating agent is the immediate one.
    let requesters = update_requesters(&user, &agent_id).await?;
    assert_eq!(requesters.len(), 2, "{requesters:?}");
    for requester in requesters {
        let PublicPrincipal::Account(account) = &requester.original else {
            panic!("expected the account that called the updating agent, got {requester:?}");
        };
        assert_eq!(account.account_id, user.account_id);
        let PublicPrincipal::Agent(agent) = &requester.immediate else {
            panic!("expected the updating agent as the immediate requester, got {requester:?}");
        };
        assert_eq!(agent.agent_id, updater.agent_id);
        assert_eq!(agent.agent_type, "GolemHostApi");
        assert!(requester.tokens.is_empty());
    }
    Ok(())
}

/// The requester of every `PendingUpdate` and every queued manual update in the agent's public
/// oplog, in oplog order.
async fn update_requesters(
    user: &impl TestDsl,
    agent_id: &OwnedAgentId,
) -> anyhow::Result<Vec<PublicCaller>> {
    Ok(user
        .get_oplog(agent_id, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .filter_map(|entry| match entry.entry {
            PublicOplogEntry::PendingUpdate(params) => Some(params.requester),
            PublicOplogEntry::PendingAgentInvocation(params) => match params.invocation {
                golem_common::model::oplog::PublicAgentInvocation::ManualUpdate(manual) => {
                    Some(manual.requester)
                }
                _ => None,
            },
            _ => None,
        })
        .collect())
}

/// The requester is the account of the REST request's token, in both roles, without tokens or
/// claims: its pair is the Golem issuer and `account:<id>`.
fn assert_requested_by_the_account(requester: &PublicCaller, account_id: &AccountId) {
    let PublicPrincipal::Account(account) = &requester.original else {
        panic!("expected the account as the requester, got {requester:?}");
    };
    assert_eq!(&account.account_id, account_id);
    assert_eq!(
        account.pair,
        golem_common::model::caller::Pair::new(
            golem_test_framework::components::TEST_GOLEM_ISSUER,
            format!("account:{}", account_id.0.hyphenated()),
        )
    );
    assert_eq!(
        account.authentication,
        golem_common::model::caller::AccountAuthentication::ApiToken
    );
    assert_eq!(requester.immediate, requester.original);
    assert!(requester.tokens.is_empty());
    let json = serde_json::to_value(requester).unwrap();
    assert!(json["original"].get("claims").is_none(), "{json}");
}

/// An automatic update through REST records the account of the request as its requester, in the
/// admission and in the strategy entry that the executor writes later.
#[test]
#[tracing::instrument]
#[timeout(300000)]
async fn rest_update_records_the_requester(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "it_agent_update_v1_release")
        .name("it:agent-update")
        .unique()
        .store()
        .await?;
    let parsed_agent_id = agent_key!("UpdateTest");
    let agent_id = user
        .start_agent(&component.id, parsed_agent_id.clone())
        .await?;
    let updated_component = user
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;

    user.auto_update_worker(&agent_id, updated_component.revision, false)
        .await?;
    user.invoke_and_await_agent(&component, &parsed_agent_id, "f2", data_value!())
        .await?;
    assert_eq!(
        user.get_worker_metadata(&agent_id)
            .await?
            .component_revision,
        updated_component.revision
    );

    let requesters = update_requesters(&user, &agent_id).await?;
    assert_eq!(requesters.len(), 2, "{requesters:?}");
    for requester in &requesters {
        assert_requested_by_the_account(requester, &user.account_id);
    }
    Ok(())
}

/// A manual update through REST records the account of the request in the queued manual update
/// and in the `PendingUpdate` written after the snapshot save.
#[test]
#[tracing::instrument]
#[timeout(300000)]
async fn rest_manual_update_records_the_requester(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    // Revision 2 saves a snapshot and revision 3 loads it, so the manual update succeeds.
    let component = user
        .component(&env.id, "it_agent_update_v2_release")
        .name("it:agent-update")
        .unique()
        .store()
        .await?;
    let parsed_agent_id = agent_key!("UpdateTest");
    let agent_id = user
        .start_agent(&component.id, parsed_agent_id.clone())
        .await?;
    let target = user
        .update_component(&component.id, "it_agent_update_v3_release")
        .await?;

    user.manual_update_worker(&agent_id, target.revision, false)
        .await?;
    user.wait_for_component_revision(&agent_id, target.revision, Duration::from_secs(60))
        .await?;

    let requesters = update_requesters(&user, &agent_id).await?;
    assert_eq!(requesters.len(), 2, "{requesters:?}");
    for requester in &requesters {
        assert_requested_by_the_account(requester, &user.account_id);
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn get_oplog_1(deps: &EnvBasedTestDependencies, _tracing: &Tracing) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "golem_it_host_api_tests_release")
        .name("golem-it:host-api-tests")
        .store()
        .await?;

    let parsed_agent_id = agent_key!("GolemHostApi", "getoplog1");
    let agent_id = user
        .start_agent(&component.id, parsed_agent_id.clone())
        .await?;

    let idempotency_key1 = IdempotencyKey::fresh();
    let idempotency_key2 = IdempotencyKey::fresh();

    user.invoke_and_await_agent(
        &component,
        &parsed_agent_id,
        "generate_idempotency_keys",
        data_value!(),
    )
    .await?;

    user.invoke_and_await_agent_with_key(
        &component,
        &parsed_agent_id,
        &idempotency_key1,
        "generate_idempotency_keys",
        data_value!(),
    )
    .await?;

    user.invoke_and_await_agent_with_key(
        &component,
        &parsed_agent_id,
        &idempotency_key2,
        "generate_idempotency_keys",
        data_value!(),
    )
    .await?;

    let oplog = user.get_oplog(&agent_id, OplogIndex::INITIAL).await?;

    assert_eq!(oplog[0].oplog_index, OplogIndex::INITIAL);
    assert!(matches!(&oplog[0].entry, PublicOplogEntry::Create(_)));

    let invoke_count = oplog
        .iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(
                AgentInvocationStartedParams { invocation: golem_common::model::oplog::PublicAgentInvocation::AgentMethodInvocation(params), .. }
            ) if params.method_name == "generate_idempotency_keys")
        })
        .count();
    assert!(
        invoke_count >= 3,
        "Expected at least 3 AgentInvocationStarted entries for golem:agent/guest.{{invoke}}, got {invoke_count}"
    );

    // Each start shows the calling account in both roles and no tokens. An account has no claims.
    let callers = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
                invocation:
                    golem_common::model::oplog::PublicAgentInvocation::AgentMethodInvocation(params),
                ..
            }) if params.method_name == "generate_idempotency_keys" => Some(&params.caller),
            _ => None,
        })
        .collect::<Vec<_>>();
    for caller in callers {
        let golem_common::model::caller::PublicPrincipal::Account(account) = &caller.original
        else {
            panic!("expected the calling account at the root, got {caller:?}");
        };
        assert_eq!(account.account_id, user.account_id);
        assert_eq!(account.pair.subject, format!("account:{}", user.account_id));
        assert_eq!(
            account.authentication,
            golem_common::model::caller::AccountAuthentication::ApiToken
        );
        assert_eq!(caller.immediate, caller.original);
        assert!(caller.tokens.is_empty());
    }

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn search_oplog_1(deps: &EnvBasedTestDependencies, _tracing: &Tracing) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;

    let repo_id = agent_key!("Repository", "searchoplog1");
    let agent_id = user.start_agent(&component.id, repo_id.clone()).await?;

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

    user.invoke_and_await_agent(
        &component,
        &repo_id,
        "add",
        data_value!("G1002", "Mud Golem"),
    )
    .await?;

    user.invoke_and_await_agent(&component, &repo_id, "list", data_value!())
        .await?;

    user.get_oplog(&agent_id, OplogIndex::INITIAL).await?;

    let result1 = user.search_oplog(&agent_id, "G1002").await?;

    let result2 = user.search_oplog(&agent_id, "imported-function").await?;

    let result3 = user.search_oplog(&agent_id, "G1001 OR G1000").await?;

    assert_eq!(result1.len(), 2, "G1002"); // TODO: this is temporarily not working because of using the dynamic invoke API and not having structured information in the oplog
    // Includes the core initializer's monotonic clock call.
    assert_eq!(result2.len(), 3, "imported-function");
    assert_eq!(result3.len(), 2, "id:G1001 OR id:G1000");

    // A query combines with a range: only the matches in the range are returned.
    let (first, second) = (result1[0].oplog_index, result1[1].oplog_index);
    let last = OplogIndex::from_u64(user.get_oplog_last_index(&agent_id).await?);
    let range = |from: OplogIndex, to: OplogIndex| OplogRange::new(Some(from), Some(to)).unwrap();
    let from_after_the_first_match = user
        .read_oplog(&agent_id, range(first.next(), last), Some("G1002"))
        .await?;
    assert_eq!(from_after_the_first_match, vec![result1[1].clone()]);
    let to_before_the_second_match = user
        .read_oplog(
            &agent_id,
            range(first, OplogIndex::from_u64(second.as_u64() - 1)),
            Some("G1002"),
        )
        .await?;
    assert_eq!(to_before_the_second_match, vec![result1[0].clone()]);
    let between_the_matches = user
        .read_oplog(&agent_id, range(first, second), None)
        .await?;
    assert_eq!(
        between_the_matches
            .iter()
            .map(|entry| entry.oplog_index.as_u64())
            .collect::<Vec<_>>(),
        (first.as_u64()..=second.as_u64()).collect::<Vec<_>>()
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout(600000)]
async fn worker_recreation(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "golem_it_agent_rpc_rust_release")
        .name("golem-it:agent-rpc-rust")
        .store()
        .await?;

    let parsed_agent_id = agent_key!("RpcCounter", "recreation");
    let agent_id = user
        .start_agent(&component.id, parsed_agent_id.clone())
        .await?;

    // Doing many requests, so parts of the oplog gets archived
    for _ in 1..=1200 {
        user.invoke_and_await_agent(&component, &parsed_agent_id, "inc_by", data_value!(1u64))
            .await?;
    }

    let result1 = user
        .invoke_and_await_agent(&component, &parsed_agent_id, "get_value", data_value!())
        .await?;

    tokio::time::sleep(Duration::from_secs(2)).await;

    user.delete_worker(&agent_id).await?;

    // Invoking again should create a new worker
    user.invoke_and_await_agent(&component, &parsed_agent_id, "inc_by", data_value!(1u64))
        .await?;

    let result2 = user
        .invoke_and_await_agent(&component, &parsed_agent_id, "get_value", data_value!())
        .await?;

    user.delete_worker(&agent_id).await?;

    // Also if we explicitly create a new one
    let _agent_id = user
        .start_agent(&component.id, parsed_agent_id.clone())
        .await?;

    let result3 = user
        .invoke_and_await_agent(&component, &parsed_agent_id, "get_value", data_value!())
        .await?;

    let result1_value = result1
        .into_return_value()
        .expect("Expected a return value");
    let result2_value = result2
        .into_return_value()
        .expect("Expected a return value");
    let result3_value = result3
        .into_return_value()
        .expect("Expected a return value");

    assert_eq!(result1_value, SchemaValue::U64(1200));
    assert_eq!(result2_value, SchemaValue::U64(1));
    assert_eq!(result3_value, SchemaValue::U64(0));

    Ok(())
}

/// When a worker is deleted and a new worker is created with the same agent ID, any
/// scheduled invocations that targeted the original worker must NOT fire on the new instance.
#[test]
#[tracing::instrument]
#[timeout(120000)]
async fn stale_scheduled_invocation_dropped_after_worker_recreation(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "golem_it_agent_rpc_rust_release")
        .name("golem-it:agent-rpc-rust")
        .store()
        .await?;

    // Create the server worker that will be the target of the scheduled invocation.
    let server_parsed = agent_key!("ScheduledInvocationServer", "stale-sched-server");
    let server_agent_id = user
        .start_agent(&component.id, server_parsed.clone())
        .await?;

    // Create the client worker that will *schedule* an invocation on the server via wasm-rpc.
    // test1() schedules `inc_global_by(1)` on the given server 200ms in the future.
    let client_parsed = agent_key!("ScheduledInvocationClient", "stale-sched-client");
    user.start_agent(&component.id, client_parsed.clone())
        .await?;

    // Schedule the invocation. At this point `target_worker_fingerprint` is set to the
    // server's UUID fingerprint inside the KV store.
    user.invoke_and_await_agent(
        &component,
        &client_parsed,
        "test1",
        data_value!("stale-sched-server"),
    )
    .await?;

    // Delete the original server worker immediately — before the 200ms fires.
    user.delete_worker(&server_agent_id).await?;

    // Recreate a brand-new worker with the same agent ID. It gets a fresh UUID fingerprint.
    user.start_agent(&component.id, server_parsed.clone())
        .await?;

    // Wait well past the 200ms scheduled time so the scheduler has time to process the entry.
    sleep(Duration::from_secs(5)).await;

    // The new worker's counter must still be 0 — the stale invocation must have been dropped.
    let result = user
        .invoke_and_await_agent(
            &component,
            &server_parsed,
            "get_global_value",
            data_value!(),
        )
        .await?
        .into_return_value()
        .expect("Expected a return value");

    assert_eq!(
        result,
        SchemaValue::U64(0),
        "Stale scheduled invocation was unexpectedly delivered to the recreated worker"
    );

    Ok(())
}

/// A schedule on an agent owned by another executor is committed in the target's own oplog
/// before the scheduling call returns, and runs once at its deadline.
#[test]
#[tracing::instrument]
#[timeout(120000)]
async fn cross_executor_schedule_commits_in_the_target_oplog(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::PublicAgentInvocation;

    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "golem_it_agent_rpc_rust_release")
        .name("golem-it:agent-rpc-rust")
        .unique()
        .store()
        .await?;
    let routing_table = deps.shard_manager().get_routing_table().await?;
    let client_type_id = agent_type_id(
        &user,
        &component,
        &AgentTypeName("ScheduledInvocationClient".to_string()),
    )
    .await?;
    let server_type_id = agent_type_id(
        &user,
        &component,
        &AgentTypeName("ScheduledInvocationServer".to_string()),
    )
    .await?;
    let (client_parsed, server_name) = (0..10_000)
        .find_map(|index| {
            let client = agent_key!("ScheduledInvocationClient", format!("cross-client-{index}"));
            let server_name = format!("cross-server-{index}");
            let server = agent_key!("ScheduledInvocationServer", server_name.clone());
            let client_pod = routing_table.lookup(
                &keyed_agent_id(&component, client_type_id, &client)
                    .ok()?
                    .agent_id,
            )?;
            let server_pod = routing_table.lookup(
                &keyed_agent_id(&component, server_type_id, &server)
                    .ok()?
                    .agent_id,
            )?;
            (client_pod != server_pod).then_some((client, server_name))
        })
        .ok_or_else(|| anyhow!("no client and server agent IDs on different executors"))?;
    let server_parsed = agent_key!("ScheduledInvocationServer", server_name.clone());
    let server = user
        .start_agent(&component.id, server_parsed.clone())
        .await?;
    user.start_agent(&component.id, client_parsed.clone())
        .await?;

    let due = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(5);
    user.invoke_and_await_agent(
        &component,
        &client_parsed,
        "schedule_at",
        data_value!(
            server_name.clone(),
            due.as_second() as u64,
            due.subsec_nanosecond() as u32
        ),
    )
    .await?;
    let scheduled_key = |oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex]| {
        oplog.iter().find_map(|entry| match &entry.entry {
            PublicOplogEntry::PendingAgentInvocation(pending) if pending.not_before.is_some() => {
                match &pending.invocation {
                    PublicAgentInvocation::AgentMethodInvocation(method) => {
                        Some(method.invocation_id)
                    }
                    _ => None,
                }
            }
            _ => None,
        })
    };
    let key = scheduled_key(&user.get_oplog(&server, OplogIndex::INITIAL).await?)
        .ok_or_else(|| anyhow!("the schedule must be committed in the target oplog"))?;
    assert!(
        jiff::Timestamp::now() < due,
        "the commit must be observed before the deadline"
    );

    let counter = || async {
        user.invoke_and_await_agent(
            &component,
            &server_parsed,
            "get_global_value",
            data_value!(),
        )
        .await?
        .into_typed::<u64>()
    };
    tokio::time::timeout(Duration::from_secs(60), async {
        while counter().await? < 17 {
            sleep(Duration::from_millis(200)).await;
        }
        anyhow::Ok(())
    })
    .await
    .map_err(|_| anyhow!("the scheduled invocation never ran"))??;
    sleep(Duration::from_secs(2)).await;
    assert_eq!(counter().await?, 17);
    let starts = user
        .get_oplog(&server, OplogIndex::INITIAL)
        .await?
        .iter()
        .filter(|entry| {
            matches!(&entry.entry,
                PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
                    invocation: PublicAgentInvocation::AgentMethodInvocation(method),
                    ..
                }) if method.invocation_id == key)
        })
        .count();
    assert_eq!(starts, 1);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout(600000)]
async fn worker_use_initial_files(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, "it_initial_file_system_release")
        .name("golem-it:initial-file-system")
        .unique()
        .with_files(
            "FileReadWrite",
            &[
                IFSEntry {
                    source_path: PathBuf::from("initial-file-system/files/foo.txt"),
                    target_path: CanonicalFilePath::from_abs_str("/foo.txt").unwrap(),
                    permissions: AgentFilePermissions::ReadOnly,
                },
                IFSEntry {
                    source_path: PathBuf::from("initial-file-system/files/baz.txt"),
                    target_path: CanonicalFilePath::from_abs_str("/bar/baz.txt").unwrap(),
                    permissions: AgentFilePermissions::ReadWrite,
                },
            ],
        )
        .store()
        .await?;

    let mut env = HashMap::new();
    env.insert("RUST_BACKTRACE".to_string(), "full".to_string());
    let parsed_agent_id = agent_key!("FileReadWrite", "initial-file-read-write-1");
    let agent_id = user
        .start_agent_with(&component.id, parsed_agent_id.clone(), env, Vec::new())
        .await?;

    let result = user
        .invoke_and_await_agent(&component, &parsed_agent_id, "run", data_value!())
        .await?;

    user.check_oplog_is_queryable(&agent_id).await?;

    let result = result
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;

    assert_eq!(
        result,
        SchemaValue::Tuple {
            elements: vec![
                SchemaValue::Option {
                    inner: Some(Box::new(SchemaValue::String("foo\n".to_string())))
                },
                SchemaValue::Option { inner: None },
                SchemaValue::Option { inner: None },
                SchemaValue::Option {
                    inner: Some(Box::new(SchemaValue::String("baz\n".to_string())))
                },
                SchemaValue::Option {
                    inner: Some(Box::new(SchemaValue::String("hello world".to_string())))
                },
            ]
        }
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout(600000)]
async fn worker_list_files(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, "it_initial_file_system_release")
        .name("golem-it:initial-file-system")
        .unique()
        .with_files(
            "FileReadWrite",
            &[
                IFSEntry {
                    source_path: PathBuf::from("initial-file-system/files/foo.txt"),
                    target_path: CanonicalFilePath::from_abs_str("/foo.txt").unwrap(),
                    permissions: AgentFilePermissions::ReadOnly,
                },
                IFSEntry {
                    source_path: PathBuf::from("initial-file-system/files/baz.txt"),
                    target_path: CanonicalFilePath::from_abs_str("/bar/baz.txt").unwrap(),
                    permissions: AgentFilePermissions::ReadWrite,
                },
                IFSEntry {
                    source_path: PathBuf::from("initial-file-system/files/baz.txt"),
                    target_path: CanonicalFilePath::from_abs_str("/baz.txt").unwrap(),
                    permissions: AgentFilePermissions::ReadWrite,
                },
            ],
        )
        .store()
        .await?;

    let agent_id = agent_key!("FileReadWrite", "worker-list-files-1");
    let agent_id = user.start_agent(&component.id, agent_id).await?;

    let result = user.get_file_system_node(&agent_id, "/").await?;

    let mut result = result
        .into_iter()
        .map(|e| AgentFileSystemNode {
            last_modified: 0,
            ..e
        })
        .collect::<Vec<_>>();

    result.sort_by_key(|e| e.name.clone());

    assert_eq!(
        result,
        vec![
            AgentFileSystemNode {
                name: "bar".to_string(),
                last_modified: 0,
                kind: AgentFileSystemNodeKind::Directory,
                permissions: None,
                size: None
            },
            AgentFileSystemNode {
                name: "baz.txt".to_string(),
                last_modified: 0,
                kind: AgentFileSystemNodeKind::File,
                permissions: Some(AgentFilePermissions::ReadWrite),
                size: Some(4),
            },
            AgentFileSystemNode {
                name: "foo.txt".to_string(),
                last_modified: 0,
                kind: AgentFileSystemNodeKind::File,
                permissions: Some(AgentFilePermissions::ReadOnly),
                size: Some(4)
            },
        ]
    );

    let result = user.get_file_system_node(&agent_id, "/bar").await?;

    let mut result = result
        .into_iter()
        .map(|e| AgentFileSystemNode {
            last_modified: 0,
            ..e
        })
        .collect::<Vec<_>>();

    result.sort_by_key(|e| e.name.clone());

    assert_eq!(
        result,
        vec![AgentFileSystemNode {
            name: "baz.txt".to_string(),
            last_modified: 0,
            kind: AgentFileSystemNodeKind::File,
            permissions: Some(AgentFilePermissions::ReadWrite),
            size: Some(4),
        },]
    );

    let result = user.get_file_system_node(&agent_id, "/baz.txt").await?;

    let mut result = result
        .into_iter()
        .map(|e| AgentFileSystemNode {
            last_modified: 0,
            ..e
        })
        .collect::<Vec<_>>();

    result.sort_by_key(|e| e.name.clone());

    assert_eq!(
        result,
        vec![AgentFileSystemNode {
            name: "baz.txt".to_string(),
            last_modified: 0,
            kind: AgentFileSystemNodeKind::File,
            permissions: Some(AgentFilePermissions::ReadWrite),
            size: Some(4),
        },]
    );

    user.check_oplog_is_queryable(&agent_id).await?;

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout(600000)]
async fn worker_read_files(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, "it_initial_file_system_release")
        .name("golem-it:initial-file-system")
        .unique()
        .with_files(
            "FileReadWrite",
            &[
                IFSEntry {
                    source_path: PathBuf::from("initial-file-system/files/foo.txt"),
                    target_path: CanonicalFilePath::from_abs_str("/foo.txt").unwrap(),
                    permissions: AgentFilePermissions::ReadOnly,
                },
                IFSEntry {
                    source_path: PathBuf::from("initial-file-system/files/baz.txt"),
                    target_path: CanonicalFilePath::from_abs_str("/bar/baz.txt").unwrap(),
                    permissions: AgentFilePermissions::ReadWrite,
                },
            ],
        )
        .store()
        .await?;

    let mut env = HashMap::new();
    env.insert("RUST_BACKTRACE".to_string(), "full".to_string());
    let parsed_agent_id = agent_key!("FileReadWrite", "initial-file-read-write-3");
    let agent_id = user
        .start_agent_with(&component.id, parsed_agent_id.clone(), env, Vec::new())
        .await?;

    // run the worker so it can update the files.
    let _ = user
        .invoke_and_await_agent(&component, &parsed_agent_id, "run", data_value!())
        .await?;

    let result1 = user.get_file_contents(&agent_id, "/foo.txt").await?;
    let result1 = std::str::from_utf8(&result1).unwrap();

    let result2 = user.get_file_contents(&agent_id, "/bar/baz.txt").await?;
    let result2 = std::str::from_utf8(&result2).unwrap();

    user.check_oplog_is_queryable(&agent_id).await?;

    assert_eq!(result1, "foo\n");
    assert_eq!(result2, "hello world");

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout(600000)]
async fn worker_initial_files_after_automatic_worker_update(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, "it_initial_file_system_release")
        .name("golem-it:initial-file-system")
        .with_files(
            "FileReadWrite",
            &[
                IFSEntry {
                    source_path: PathBuf::from("initial-file-system/files/foo.txt"),
                    target_path: CanonicalFilePath::from_abs_str("/foo.txt").unwrap(),
                    permissions: AgentFilePermissions::ReadOnly,
                },
                IFSEntry {
                    source_path: PathBuf::from("initial-file-system/files/baz.txt"),
                    target_path: CanonicalFilePath::from_abs_str("/bar/baz.txt").unwrap(),
                    permissions: AgentFilePermissions::ReadWrite,
                },
            ],
        )
        .store()
        .await?;

    let parsed_agent_id = agent_key!("FileReadWrite", "initial-file-read-write-1");
    let agent_id = user
        .start_agent(&component.id, parsed_agent_id.clone())
        .await?;

    // run the worker so it can update the files.
    let _ = user
        .invoke_and_await_agent(&component, &parsed_agent_id, "run", data_value!())
        .await?;

    let updated_component = user
        .update_component_with_files(
            &component.id,
            "FileReadWrite",
            "it_initial_file_system_release",
            vec![
                IFSEntry {
                    source_path: PathBuf::from("initial-file-system/files/foo.txt"),
                    target_path: CanonicalFilePath::from_abs_str("/foo.txt").unwrap(),
                    permissions: AgentFilePermissions::ReadOnly,
                },
                IFSEntry {
                    source_path: PathBuf::from("initial-file-system/files/baz.txt"),
                    target_path: CanonicalFilePath::from_abs_str("/bar/baz.txt").unwrap(),
                    permissions: AgentFilePermissions::ReadWrite,
                },
                IFSEntry {
                    source_path: PathBuf::from("initial-file-system/files/baz.txt"),
                    target_path: CanonicalFilePath::from_abs_str("/baz.txt").unwrap(),
                    permissions: AgentFilePermissions::ReadWrite,
                },
            ],
        )
        .await?;

    user.auto_update_worker(&agent_id, updated_component.revision, false)
        .await?;

    let result1 = user.get_file_contents(&agent_id, "/foo.txt").await?;
    let result1 = std::str::from_utf8(&result1).unwrap();

    let result2 = user.get_file_contents(&agent_id, "/bar/baz.txt").await?;
    let result2 = std::str::from_utf8(&result2).unwrap();

    let result3 = user.get_file_contents(&agent_id, "/baz.txt").await?;
    let result3 = std::str::from_utf8(&result3).unwrap();

    assert_eq!(result1, "foo\n");
    assert_eq!(result2, "hello world");
    assert_eq!(result3, "baz\n");

    Ok(())
}

/// Test resolving a component_id from the name.
#[test]
#[tracing::instrument]
async fn resolve_components_from_name(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;

    let counter_component = user
        .component(&env.id, "golem_it_agent_rpc_rust_release")
        .name("component-resolve-target")
        .store()
        .await?;

    let resolver_component = user
        .component(&env.id, "golem_it_host_api_tests_release")
        .name("golem-it:host-api-tests")
        .store()
        .await?;

    let target_agent_id = agent_key!("RpcCounter", "counter-1");
    user.start_agent(&counter_component.id, target_agent_id)
        .await?;

    let agent_id = agent_key!("GolemHostApi", "resolver-1");
    let _resolve_worker = user
        .start_agent(&resolver_component.id, agent_id.clone())
        .await?;

    let result = user
        .invoke_and_await_agent(
            &resolver_component,
            &agent_id,
            "resolve_component",
            data_value!(),
        )
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;

    assert_eq!(
        result,
        SchemaValue::Record {
            fields: vec![
                SchemaValue::Bool(true),
                SchemaValue::Bool(true),
                SchemaValue::Bool(false),
            ]
        }
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn agent_promise_await(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, "golem_it_agent_promise")
        .name("golem-it:agent-promise")
        .store()
        .await?;

    let promise_agent_id = agent_key!("PromiseAgent", "name");
    let worker = user
        .start_agent(&component.id, promise_agent_id.clone())
        .await?;

    let result = user
        .invoke_and_await_agent(&component, &promise_agent_id, "getPromise", data_value!())
        .await?;

    let promise_id_value = result
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;
    let promise_id =
        <PromiseId as FromSchema>::from_value(&promise_id_value).map_err(|e| anyhow!("{e}"))?;

    let task = {
        let executor_clone = user.clone();
        let agent_id_clone = promise_agent_id.clone();
        let component_clone = component.clone();
        let promise_id_clone = promise_id.clone();
        tokio::spawn(
            async move {
                executor_clone
                    .invoke_and_await_agent(
                        &component_clone,
                        &agent_id_clone,
                        "awaitPromise",
                        data_value!(promise_id_clone),
                    )
                    .await
            }
            .in_current_span(),
        )
    };

    user.wait_for_status(&worker, AgentStatus::Suspended, Duration::from_secs(10))
        .await?;

    user.complete_promise(&worker.environment_id, &promise_id, b"hello".to_vec())
        .await?;

    let result = task.await??;
    assert_eq!(
        result.into_return_value(),
        Some(SchemaValue::String("hello".to_string()))
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn stream_high_volume_log_output(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, "golem_it_host_api_tests_release")
        .name("golem-it:host-api-tests")
        .store()
        .await?;

    let parsed_agent_id = agent_key!("Logging", "worker-1");
    let agent_id = user
        .start_agent(&component.id, parsed_agent_id.clone())
        .await?;

    let mut output_stream = user.make_worker_log_event_stream(&agent_id).await?;

    // simulate a slow consumer
    let output_consumer = async {
        loop {
            let event = output_stream.message().await.unwrap();
            if let Some(LogEvent {
                event: Some(log_event::Event::Stdout(inner)),
            }) = event
                && inner.message.contains("Iteration 100")
            {
                break true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await
        }
    };

    let result_future = user.invoke_and_await_agent(
        &component,
        &parsed_agent_id,
        "run_high_volume",
        data_value!(),
    );

    let (found_log_entry, result) = (output_consumer, result_future).join().await;
    result?;

    assert!(found_log_entry);

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn worker_suspends_when_running_out_of_fuel(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let plan = deps
        .registry_service()
        .low_fuel_plan()
        .context("fixture requires the low-fuel plan")?;
    let admin = deps.admin().await;
    let admin_client = admin.registry_service_client().await;

    let user = deps.user().await?;

    // set user to plan with low fuel so workers will be suspended
    admin_client
        .set_account_plan(
            &user.account_id.0,
            &AccountSetPlan {
                current_revision: AccountRevision::INITIAL,
                plan,
            },
        )
        .await?;

    let (_, env) = user.app_and_env().await?;

    let received_http_posts = Arc::new(AtomicU64::new(0));

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let host_http_port = listener.local_addr().unwrap().port();

    let http_server_task = tokio::spawn({
        let received_http_posts = received_http_posts.clone();

        async move {
            let route = Router::new().route(
                "/",
                post(async move |headers: HeaderMap, body: Bytes| {
                    received_http_posts.fetch_add(1, Ordering::AcqRel);
                    let header = headers.get("X-Test").unwrap().to_str().unwrap();
                    let body = String::from_utf8(body.to_vec()).unwrap();
                    format!("response is {header} {body}")
                }),
            );

            axum::serve(listener, route).await.unwrap();
        }
        .in_current_span()
    });

    let component = user
        .component(&env.id, "golem_it_http_tests_release")
        .name("golem-it:http-tests")
        .store()
        .await?;

    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());
    env.insert("RUST_BACKTRACE".to_string(), "full".to_string());

    let http_agent_id = agent_key!("HttpClient");
    let type_id = agent_type_id(&user, &component, &http_agent_id.agent_type).await?;
    let agent_id = keyed_agent_id(&component, type_id, &http_agent_id)?;
    let create = user.start_agent_with(&component.id, http_agent_id.clone(), env, Vec::new());
    tokio::pin!(create);
    tokio::select! {
        result = &mut create => { result?; },
        result = tokio::time::timeout(Duration::from_secs(30), async {
            while user.get_worker_metadata_opt(&agent_id).await?.is_none() {
                tokio::task::yield_now().await;
            }
            anyhow::Ok(())
        }) => { result??; },
    }

    let invoker_task = tokio::spawn({
        let user = user.clone();
        let component = component.clone();
        let agent_id = http_agent_id.clone();
        async move {
            loop {
                let _ = user
                    .invoke_and_await_agent(&component, &agent_id, "run", data_value!())
                    .await;
            }
        }
    });

    user.wait_for_status(&agent_id, AgentStatus::Suspended, Duration::from_secs(10))
        .await?;

    let http_post_count_1 = received_http_posts.load(Ordering::Acquire);
    assert!(http_post_count_1 < 5);

    // just resuming the worker does not allow it finish running.
    user.resume(&agent_id, false).await?;
    user.wait_for_status(&agent_id, AgentStatus::Suspended, Duration::from_secs(10))
        .await?;

    let http_post_count_2 = received_http_posts.load(Ordering::Acquire);
    assert!((http_post_count_2 - http_post_count_1) < 5);

    invoker_task.abort();
    http_server_task.abort();

    Ok(())
}

#[test]
#[tracing::instrument]
async fn agent_await_parallel_rpc_calls(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, "golem_it_agent_rpc")
        .name("golem-it:agent-rpc")
        .store()
        .await?;

    let unique_id = Uuid::new_v4();
    let agent_id = agent_key!("TestAgent", unique_id.to_string());
    let _agent_id = user.start_agent(&component.id, agent_id.clone()).await?;

    user.invoke_and_await_agent(&component, &agent_id, "run", data_value!(20f64))
        .await?;

    Ok(())
}

#[test]
#[tracing::instrument]
async fn agent_update_constructor_signature(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, "it_agent_update_v1_release")
        .name("it:agent-update")
        .with_agent_config(
            "CounterAgent",
            vec![AgentConfigEntryDto {
                path: vec!["var1".to_string()],
                value: serde_json::Value::String("value1".to_string()).into(),
            }],
        )
        .store()
        .await?;

    let agent1_id = agent_key!("CounterAgent", "agent1");
    let agent1 = user.start_agent(&component.id, agent1_id.clone()).await?;
    let result1a = user
        .invoke_and_await_agent(&component, &agent1_id, "increment", data_value!())
        .await?;
    assert_eq!(result1a.into_return_value(), Some(SchemaValue::U32(1)));

    let old_singleton_id = agent_key!("Caller");
    let old_singleton = user
        .start_agent(&component.id, old_singleton_id.clone())
        .await?;
    user.log_output(&old_singleton).await?;

    let result1b = user
        .invoke_and_await_agent(
            &component,
            &old_singleton_id,
            "call",
            data_value!(golem_schema::model::AgentId::from(agent1.agent_id.0)),
        )
        .await?;
    assert_eq!(result1b.into_return_value(), Some(SchemaValue::U32(2)));

    user.update_component(&component.id, "it_agent_update_v2_release")
        .await?;

    let agent2_id = agent_key!("CounterAgent", 123u64);
    let agent2 = user.start_agent(&component.id, agent2_id.clone()).await?;
    let result2a = user
        .invoke_and_await_agent(&component, &agent2_id, "increment", data_value!())
        .await?;
    assert_eq!(result2a.into_return_value(), Some(SchemaValue::U32(1)));

    let new_singleton_id = agent_key!("NewCaller");
    let _new_singleton = user
        .start_agent(&component.id, new_singleton_id.clone())
        .await?;
    let result2b = user
        .invoke_and_await_agent(&component, &new_singleton_id, "call", data_value!(123u64))
        .await?;
    assert_eq!(result2b.into_return_value(), Some(SchemaValue::U32(2)));

    let old_key_error = user
        .invoke_and_await_agent(&component, &agent1_id, "increment", data_value!())
        .await
        .expect_err("a key must satisfy the deployed constructor schema");
    assert!(matches!(
        old_key_error.downcast_ref::<golem_client::Error<AgentError>>(),
        Some(golem_client::Error::Item(AgentError::Error400(body)))
            if body.code == golem_common::base_model::api::error_code::TYPE_CHECKER_ERROR
    ));

    // The existing agent keeps its constructor schema and is reachable by ID.
    let result3a = invoke_and_await_agent_by_id(
        &user,
        &agent1_id.agent_type,
        &agent1,
        "increment",
        data_value!(),
    )
    .await?;

    let result4a = user
        .invoke_and_await_agent(&component, &agent2_id, "increment", data_value!())
        .await?;

    assert_eq!(result3a.into_return_value(), Some(SchemaValue::U32(3)));
    assert_eq!(result4a.into_return_value(), Some(SchemaValue::U32(3)));

    // Still able to do RPC
    let result3b = invoke_and_await_agent_by_id(
        &user,
        &old_singleton_id.agent_type,
        &old_singleton,
        "call",
        data_value!(golem_schema::model::AgentId::from(agent1.agent_id.0)),
    )
    .await?;
    assert_eq!(result3b.into_return_value(), Some(SchemaValue::U32(4)));

    let result4b = user
        .invoke_and_await_agent(&component, &new_singleton_id, "call", data_value!(123u64))
        .await?;
    assert_eq!(result4b.into_return_value(), Some(SchemaValue::U32(4)));

    // Enumerate agents
    let mut result = HashSet::new();
    for agent_type in ["CounterAgent", "Caller", "NewCaller"] {
        let agent_type = AgentTypeName(agent_type.to_string());
        let mut cursor = ScanCursor::default();
        loop {
            let (next_cursor, page) = user
                .get_workers_metadata(
                    &component.environment_id,
                    &agent_type,
                    None,
                    cursor,
                    2,
                    true,
                )
                .await?;
            result.extend(page.into_iter().filter_map(|agent| agent.canonical_key));
            match next_cursor {
                Some(next_cursor) => cursor = next_cursor,
                None => break,
            }
        }
    }

    assert_eq!(
        result,
        HashSet::from_iter(vec![
            "CounterAgent(\"agent1\")".to_string(),
            "CounterAgent(123)".to_string(),
            "NewCaller()".to_string(),
            "Caller()".to_string()
        ])
    );

    // Get their metadata
    let _metadata1 = user.get_worker_metadata(&agent1).await?;
    let _metadata2 = user.get_worker_metadata(&agent2).await?;

    Ok(())
}

#[test]
#[tracing::instrument]
async fn deployment_invalidates_agent_resolution_cache(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;

    // Deploy v1: it_agent_update_v1_release has CounterAgent with increment() but NO decrement()
    let component = user
        .component(&env.id, "it_agent_update_v1_release")
        .name("it:agent-update")
        .with_agent_config(
            "CounterAgent",
            vec![AgentConfigEntryDto {
                path: vec!["var1".to_string()],
                value: serde_json::Value::String("value1".to_string()).into(),
            }],
        )
        .store()
        .await?;

    // Invoke CounterAgent.increment() — this populates the worker-service agent resolution
    // cache with the v1 deployment's component_id and revision.
    let agent_id = agent_key!("CounterAgent", "cache-test-1");
    let _agent = user.start_agent(&component.id, agent_id.clone()).await?;
    let result_v1 = user
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;
    assert_eq!(result_v1.into_return_value(), Some(SchemaValue::U32(1)));

    // Update to v2: it_agent_update_v2_release has CounterAgent with both increment() AND
    // decrement(). This triggers a new deployment revision and invalidation event.
    // The agent type name "CounterAgent" is the same in both versions, so the cache
    // entry from v1 must be invalidated for v2's resolution to take effect.
    user.update_component(&component.id, "it_agent_update_v2_release")
        .await?;

    // Allow invalidation event to propagate through gRPC stream to worker-service cache
    sleep(Duration::from_secs(1)).await;

    // Invoke CounterAgent.decrement() — this method only exists in v2.
    // If the cache were stale (still pointing to v1's component), the worker-service
    // would resolve to v1's component which has no decrement(), and this call would fail.
    // Success proves the cache was invalidated and the new deployment is being used.
    let agent_v2_id = agent_key!("CounterAgent", 42u64);
    let _agent_v2 = user.start_agent(&component.id, agent_v2_id.clone()).await?;
    let result_v2 = user
        .invoke_and_await_agent(&component, &agent_v2_id, "decrement", data_value!())
        .await?;
    // Counter starts at 0, decrement returns option::none
    assert_eq!(
        result_v2.into_return_value(),
        Some(SchemaValue::Option { inner: None })
    );

    Ok(())
}

/// A worker making HTTP calls is suspended when the account's monthly HTTP
/// call limit is exhausted. When `remaining_http_calls() == 0`, the host function
/// `handle()` raises `WorkerMonthlyHttpCallBudgetExhausted` which maps to
/// `TryStop` — suspending the worker before the HTTP call is even made.
///
/// Uses the `low_http_calls` plan (monthly HTTP limit = 1): one call succeeds,
/// the second exhausts the budget and the worker is suspended.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn worker_suspends_when_monthly_http_call_limit_exhausted(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let plan = deps
        .registry_service()
        .low_http_calls_plan()
        .context("fixture requires the low-HTTP-calls plan")?;
    let admin = deps.admin().await;
    let admin_client = admin.registry_service_client().await;

    let user = deps.user().await?;

    admin_client
        .set_account_plan(
            &user.account_id.0,
            &AccountSetPlan {
                current_revision: AccountRevision::INITIAL,
                plan,
            },
        )
        .await?;

    let (_, env) = user.app_and_env().await?;

    let received_http_posts = Arc::new(AtomicU64::new(0));
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let host_http_port = listener.local_addr().unwrap().port();

    let http_server_task = tokio::spawn({
        let received_http_posts = received_http_posts.clone();
        async move {
            let route = Router::new().route(
                "/",
                post(async move || {
                    received_http_posts.fetch_add(1, Ordering::AcqRel);
                    "ok"
                }),
            );
            axum::serve(listener, route).await.unwrap();
        }
        .in_current_span()
    });

    let component = user
        .component(&env.id, "golem_it_http_tests_release")
        .name("golem-it:http-tests")
        .store()
        .await?;

    let mut env_vars = HashMap::new();
    env_vars.insert("PORT".to_string(), host_http_port.to_string());

    let http_agent_id = agent_key!("HttpClient");
    let agent_id = user
        .start_agent_with(&component.id, http_agent_id.clone(), env_vars, Vec::new())
        .await?;

    // First `run` succeeds — consumes the 1 available HTTP call (remaining → 0).
    user.invoke_and_await_agent(&component, &http_agent_id, "run", data_value!())
        .await?;

    // Fire-and-forget a second `run`. When the worker processes it in live mode,
    // `record_monthly_http_call()` traps immediately (before the HTTP call is made)
    // with WorkerMonthlyHttpCallBudgetExhausted → TryStop → Suspended.
    user.invoke_agent(&component, &http_agent_id, "run", data_value!())
        .await?;

    user.wait_for_status(&agent_id, AgentStatus::Suspended, Duration::from_secs(30))
        .await?;

    let http_count = received_http_posts.load(Ordering::Acquire);
    // The trap fires before handle() is called, so only the first run's HTTP call
    // should have reached the server.
    assert!(
        http_count <= 1,
        "expected at most 1 HTTP call before suspension, got {http_count}"
    );

    http_server_task.abort();

    Ok(())
}

/// A worker making RPC calls is suspended when the account's monthly RPC call
/// limit is exhausted. The RPC host functions raise `WorkerMonthlyRpcCallBudgetExhausted`
/// → `TryStop` → `Suspended` before the RPC call is made.
///
/// Uses the `low_rpc_calls` plan (monthly RPC limit = 1).
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn worker_suspends_when_monthly_rpc_call_limit_exhausted(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let plan = deps
        .registry_service()
        .low_rpc_calls_plan()
        .context("fixture requires the low-RPC-calls plan")?;
    let admin = deps.admin().await;
    let admin_client = admin.registry_service_client().await;

    let user = deps.user().await?;

    admin_client
        .set_account_plan(
            &user.account_id.0,
            &AccountSetPlan {
                current_revision: AccountRevision::INITIAL,
                plan,
            },
        )
        .await?;

    let (_, env) = user.app_and_env().await?;

    // The agent-rpc-rust component contains both parent and child agent types.
    let component = user
        .component(&env.id, "golem_it_agent_rpc_rust_release")
        .name("golem-it:agent-rpc-rust")
        .store()
        .await?;

    let caller_id = agent_key!("RustParent", "rpc_monthly_limit_test");
    let agent_id = user.start_agent(&component.id, caller_id.clone()).await?;

    // First `spawn_child` succeeds — consumes the 1 available RPC call (remaining → 0).
    user.invoke_and_await_agent(&component, &caller_id, "spawn_child", data_value!("first"))
        .await?;

    // Fire-and-forget a second `spawn_child`. When the worker processes it in live mode,
    // `record_monthly_rpc_call()` traps immediately (before the RPC call is made)
    // with WorkerMonthlyRpcCallBudgetExhausted → TryStop → Suspended.
    user.invoke_agent(&component, &caller_id, "spawn_child", data_value!("second"))
        .await?;

    user.wait_for_status(&agent_id, AgentStatus::Suspended, Duration::from_secs(30))
        .await?;

    Ok(())
}
