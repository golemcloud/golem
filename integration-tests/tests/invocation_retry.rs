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
use crate::api::tool_env_overlay::{
    EnvOverlayObservation, HostedProbe, OBSERVE, OWNER_TERM, PROBE, empty_input,
    public_empty_input, rest_observation, run_tool_session,
};
use async_trait::async_trait;
use golem_cli::error::service::ServiceError;
use golem_cli::invocation_retry::{
    InvocationRetry, RetriedInvocation, RetryError, ServiceAgentTypes,
};
use golem_cli::oplog_export::export::DEFAULT_MAX_ENTRY_BYTES;
use golem_client::ErrorInfo;
use golem_client::api::{
    AgentClient, AgentClientLive, AgentError, ComponentClientLive, EnvironmentClientLive,
    InvocationClient, InvocationClientLive, RegistryServiceClient,
};
use golem_client::model::{
    AgentInvocationMode, AgentInvocationRequest, AgentInvocationResult, AgentKeyRequest,
    AgentReference, CreateAgentRequest, InvocationKind, InvocationOutcome, InvocationState,
    InvocationSummary, NativeToolDefinition, NativeToolDescribeRequest, NativeToolInvocationMode,
    NativeToolInvocationRequest, NativeToolInvocationResponse, NativeToolResult,
    WorkersMetadataRequest, WorkersMetadataResponse,
};
use golem_common::base_model::api::error_code;
use golem_common::base_model::deployment::DeploymentRetryPolicyDefault;
use golem_common::base_model::retry_policy::{
    ApiNeverPolicy, ApiPredicate, ApiPredicateFalse, ApiRetryPolicy,
};
use golem_common::base_model::worker::{RevertLastInvocations, RevertWorkerTarget};
use golem_common::model::AgentStatus;
use golem_common::model::application::Application;
use golem_common::model::auth::TokenSecret;
use golem_common::model::card::parse_polymorphic_permission;
use golem_common::model::component::{
    AgentFileOptions, AgentFilePath, AgentFilePermissions, ArchiveFilePath, CanonicalFilePath,
    ComponentDto, ComponentUpdate, ToolDeploymentConfigUpdate, ToolProvisionConfigUpdate,
};
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::environment::Environment;
use golem_common::model::invocation_session_public::{
    INVOCATION_SESSION_VERSION, PublicClientMessage, PublicNativeToolTarget,
};
use golem_common::model::oplog::{OplogIndex, PublicOplogEntry};
use golem_common::model::quota::{EnforcementAction, TimePeriod};
use golem_common::model::{AgentId, InvocationId};
use golem_common::model::{IdempotencyKey, OwnedAgentId, OwnedInvocationId};
use golem_common::schema::{ExternalSchemaValue, SchemaValue};
use golem_common::schema::{ExternalTypedSchemaValue, IntoSchema, IntoTypedSchemaValue};
use golem_common::schema::{FromSchema, TypedSchemaValue};
use golem_common::{agent_key, data_value};
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::invocation_session::{SessionTerminal, key_target};
use golem_test_framework::dsl::{TestDsl, TestDslExtended, build_ifs_archive, component_update};
use golem_test_framework::model::IFSEntry;
use integration_tests::agents::lookup_keyed_agent;
use integration_tests::quota::{CallCounter, provision_rate_resource};
use integration_tests::registry::{env_path, share_permissions};
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use uuid::Uuid;

inherit_test_dep!(Tracing);
inherit_test_dep!(EnvBasedTestDependencies);

const PAGE_SIZE: u64 = 100;
const EPHEMERAL_TYPE: &str = "RustEphemeralMethodFailure";
/// The argument of `fail_once`, which its successful run returns.
const FAIL_ONCE_VALUE: i64 = 5;
/// The argument of `fail_once` in its run after a revert of the first run.
const AFTER_REVERT_VALUE: i64 = 7;
const STREAMING_TOOL: &str = "streaming";
const NO_STREAM: &str = "no-stream";
const OPTIONAL_STREAMS: &str = "optional-streams";
/// The name of the `CapabilityRpcReceiver` that `send_card` sends a card to.
const CARD_RECEIVER: &str = "retry-card-receiver";
const QUOTA_RESOURCE: &str = "retry-rate";
/// The method of `QuotaRpcReceiver` that receives a quota token.
const QUOTA_METHOD: &str = "reserve_and_call_in_loop";
const CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// How long after the test a scheduled invocation runs.
const SCHEDULED_LATER: jiff::SignedDuration = jiff::SignedDuration::from_hours(1);

/// An agent whose `fail_once` invocation failed: the method fails on its first run only, so its
/// retry succeeds.
struct FailedInvocation {
    user: TestUserContext<EnvBasedTestDependencies>,
    env: Environment,
    component: ComponentDto,
    agent: OwnedAgentId,
    /// The idempotency key of the original.
    key: IdempotencyKey,
    original: OwnedInvocationId,
}

async fn failed_invocation(
    deps: &EnvBasedTestDependencies,
    name: &str,
) -> anyhow::Result<FailedInvocation> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "golem_it_agent_sdk_rust_release")
        .store()
        .await?;
    let key = agent_key!("RustMethodFailure", name);
    let agent = user.start_agent(&component.id, key.clone()).await?;
    let idempotency_key = IdempotencyKey::fresh();
    user.invoke_and_await_agent_with_key(
        &component,
        &key,
        &idempotency_key,
        "fail_once",
        data_value!(FAIL_ONCE_VALUE),
    )
    .await
    .expect_err("the first run of fail_once fails");
    let invocations = invocation_client(deps, &user.token).await;
    let found = invocations
        .lookup_invocations(
            &env.id.0,
            Some(&agent.agent_id.0),
            None,
            None,
            None,
            &idempotency_key.value,
        )
        .await?
        .invocations;
    let [summary] = found.as_slice() else {
        anyhow::bail!("the key names {} invocations", found.len());
    };
    Ok(FailedInvocation {
        original: summary.invocation_id.parse().map_err(anyhow::Error::msg)?,
        user,
        env,
        component,
        agent,
        key: idempotency_key,
    })
}

async fn invocation_client(
    deps: &EnvBasedTestDependencies,
    token: &TokenSecret,
) -> InvocationClientLive {
    deps.worker_service().invocation_http_client(token).await
}

/// Retries `original` with the clients of `token`.
async fn retry(
    deps: &EnvBasedTestDependencies,
    env: &Environment,
    token: &TokenSecret,
    original: &OwnedInvocationId,
    key: &IdempotencyKey,
) -> anyhow::Result<RetriedInvocation> {
    let agents = deps.worker_service().agent_http_client(token).await;
    retry_with(deps, env, token, &agents, original, key).await
}

/// Retries `original` with the clients of `token` and the agent client `agents`.
async fn retry_with<A: AgentClient>(
    deps: &EnvBasedTestDependencies,
    env: &Environment,
    token: &TokenSecret,
    agents: &A,
    original: &OwnedInvocationId,
    key: &IdempotencyKey,
) -> anyhow::Result<RetriedInvocation> {
    let worker_service = deps.worker_service();
    let invocations = worker_service.invocation_http_client(token).await;
    let oplog_reads = worker_service.worker_http_client(token).await;
    let registry = deps.registry_service();
    let deployment_revision = registry
        .client(token)
        .await
        .get_environment(&env.id.0)
        .await?
        .current_deployment
        .map(|deployment| deployment.deployment_revision);
    let environments = EnvironmentClientLive {
        context: registry.client_context(token).await,
    };
    let components = ComponentClientLive {
        context: registry.client_context(token).await,
    };
    InvocationRetry {
        invocations: &invocations,
        oplog_reads: &oplog_reads,
        agents,
        agent_types: &ServiceAgentTypes {
            environments: &environments,
            components: &components,
            agents: &oplog_reads,
            environment_id: env.id.0,
            deployment_revision,
        },
        environment_id: env.id.0,
        page_size: PAGE_SIZE,
        max_entry_bytes: DEFAULT_MAX_ENTRY_BYTES,
    }
    .retry(original, key)
    .await
}

fn method_result(retried: &RetriedInvocation) -> anyhow::Result<i64> {
    let Some(InvocationOutcome::Method(method)) = &retried.result else {
        anyhow::bail!("the retry has a method result: {:?}", retried.result);
    };
    let value = TypedSchemaValue::from(method.value.clone());
    i64::from_value(value.value()).map_err(|error| anyhow::anyhow!("{error}"))
}

#[test]
#[timeout("4m")]
async fn a_retry_gets_a_new_id_and_the_original_keeps_its_failure(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let failed = failed_invocation(deps, "retry-new-id").await?;
    let key = IdempotencyKey::fresh();

    let reused = retry(
        deps,
        &failed.env,
        &failed.user.token,
        &failed.original,
        &failed.key,
    )
    .await
    .expect_err("the key of the original would return the original");
    assert!(
        matches!(
            reused.downcast_ref::<RetryError>(),
            Some(RetryError::ReusesOriginalKey { .. })
        ),
        "the retry refuses the key of the original: {reused:?}"
    );

    let retried = retry(
        deps,
        &failed.env,
        &failed.user.token,
        &failed.original,
        &key,
    )
    .await?;

    assert_eq!(retried.original_invocation_id, failed.original.to_string());
    assert_eq!(retried.idempotency_key, key.value);
    assert_ne!(
        retried.invocation_id,
        failed.original.to_string(),
        "the retry is a new invocation"
    );
    assert_eq!(
        method_result(&retried)?,
        FAIL_ONCE_VALUE,
        "the retry sends the recorded parameters"
    );
    let invocations = invocation_client(deps, &failed.user.token).await;
    let original = invocations
        .get_invocation(&failed.env.id.0, &failed.original.to_string(), None)
        .await?;
    assert_eq!(original.summary.state, InvocationState::Failed);
    assert!(
        matches!(&original.result, Some(InvocationOutcome::Failure(failure))
            if failure.error.contains("method gave up once")),
        "the original keeps its failure: {:?}",
        original.result
    );
    let new = invocations
        .get_invocation(&failed.env.id.0, &retried.invocation_id, None)
        .await?;
    assert_eq!(new.summary.state, InvocationState::Completed);
    assert_eq!(new.summary.operation.as_deref(), Some("fail_once"));
    Ok(())
}

#[test]
#[timeout("4m")]
async fn a_retry_after_a_revert_sends_the_request_that_survived(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const NAME: &str = "retry-after-revert";
    let failed = failed_invocation(deps, NAME).await?;
    failed
        .user
        .revert(
            &failed.agent,
            RevertWorkerTarget::RevertLastInvocations(RevertLastInvocations {
                number_of_invocations: 1,
            }),
        )
        .await?;
    failed
        .user
        .invoke_and_await_agent_with_key(
            &failed.component,
            &agent_key!("RustMethodFailure", NAME),
            &failed.key,
            "fail_once",
            data_value!(AFTER_REVERT_VALUE),
        )
        .await
        .expect_err("the revert dropped the first run, so this run of fail_once fails again");
    let starts = failed
        .user
        .get_oplog(&failed.agent, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(params)
                if params.invocation_id == failed.original.id())
        })
        .count();
    assert_eq!(
        starts, 2,
        "the key gives the run after the revert the ID of the reverted run"
    );

    let retried = retry(
        deps,
        &failed.env,
        &failed.user.token,
        &failed.original,
        &IdempotencyKey::fresh(),
    )
    .await?;

    assert_eq!(
        method_result(&retried)?,
        AFTER_REVERT_VALUE,
        "the retry sends the request that survived the revert, not the reverted one"
    );
    Ok(())
}

/// The input of the `no-stream` command of the `streaming` tool.
#[derive(IntoSchema)]
struct StreamingInput {
    value: String,
}

/// An ephemeral agent runs one invocation only, and GOL-1085 removes ephemeral agents, so the
/// retry refuses the invocation of a method of an ephemeral agent before it sends anything.
#[test]
#[timeout("4m")]
async fn the_invocation_of_an_ephemeral_method_is_not_retried(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    user.component(&env.id, "golem_it_agent_sdk_rust_release")
        .store()
        .await?;
    let accepted = deps
        .worker_service()
        .agent_http_client(&user.token)
        .await
        .invoke_agent(
            &env.id.0,
            EPHEMERAL_TYPE,
            Some(&IdempotencyKey::fresh().value),
            &AgentInvocationRequest {
                agent_id: None,
                parameters: Some(
                    ExternalSchemaValue::try_from(SchemaValue::Record {
                        fields: vec![SchemaValue::String("retry-ephemeral".to_string())],
                    })
                    .map_err(anyhow::Error::msg)?,
                ),
                method: "increment".to_string(),
                method_parameters: ExternalSchemaValue::try_from(SchemaValue::Record {
                    fields: vec![],
                })
                .map_err(anyhow::Error::msg)?,
                mode: AgentInvocationMode::Await,
                schedule_at: None,
                expected_fingerprint: None,
            },
        )
        .await?;
    let original = OwnedInvocationId::new(
        AgentId(accepted.agent_id),
        InvocationId(accepted.idempotency_key),
    );

    let refused = retry(deps, &env, &user.token, &original, &IdempotencyKey::fresh())
        .await
        .expect_err("the retry of an ephemeral method is refused");

    assert_refused(
        &refused,
        |error| matches!(error, RetryError::EphemeralUnsupported { .. }),
        "the retry refuses an ephemeral agent",
    );
    let agent = OwnedAgentId::new(env.id, &AgentId(accepted.agent_id));
    assert_eq!(
        invocations_of(deps, &user.token, &env, &agent, Some("increment"), None)
            .await?
            .len(),
        1,
        "the refused retry submits nothing to the agent"
    );
    Ok(())
}

/// A finished invocation of the `streaming` tool hosted by a `ToolStreamingCaller` agent.
struct HostedToolInvocation {
    user: TestUserContext<EnvBasedTestDependencies>,
    provider: ComponentDto,
    app: Application,
    env: Environment,
    agent: OwnedAgentId,
    original: OwnedInvocationId,
    /// The idempotency key of the original.
    key: IdempotencyKey,
}

async fn hosted_tool_invocation(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<HostedToolInvocation> {
    let user = deps.user().await?;
    let (app, env) = user.app_and_env().await?;
    let caller = user
        .component(&env.id, "golem_it_tool_streaming_rust_caller_release")
        .name("retry:caller")
        .store()
        .await?;
    let provider = user
        .component(&env.id, "golem_it_tool_streaming_rust_provider_release")
        .name("retry:provider")
        .with_tool_agent_binding("streaming", "ToolStreamingCaller")?
        .store()
        .await?;
    let agent = user
        .start_agent(&caller.id, agent_key!("ToolStreamingCaller", "retry"))
        .await?;
    let key = IdempotencyKey::fresh();
    let response = deps
        .worker_service()
        .agent_http_client(&user.token)
        .await
        .invoke_tool(
            &env.id.0,
            Some(&key.value),
            &no_stream_request(&agent, None)?,
        )
        .await?;
    Ok(HostedToolInvocation {
        provider,
        app,
        original: response.invocation_id.parse().map_err(anyhow::Error::msg)?,
        key,
        user,
        env,
        agent,
    })
}

/// A run of the `no-stream` command on `agent`, on `expected_deployment_revision` when it is set.
fn no_stream_request(
    agent: &OwnedAgentId,
    expected_deployment_revision: Option<DeploymentRevision>,
) -> anyhow::Result<NativeToolInvocationRequest> {
    let input: ExternalTypedSchemaValue = StreamingInput {
        value: "retry".into(),
    }
    .into_typed_schema_value()?
    .try_into()
    .map_err(anyhow::Error::msg)?;
    Ok(NativeToolInvocationRequest {
        agent_id: Some(agent.agent_id.0),
        tool_name: STREAMING_TOOL.to_string(),
        command_path: vec![NO_STREAM.to_string()],
        input: Some(input),
        mode: NativeToolInvocationMode::Await,
        schedule_at: None,
        expected_fingerprint: None,
        expected_deployment_revision: expected_deployment_revision.map(|revision| revision.get()),
        refuse_provisioned_files: None,
        env_overlay: Default::default(),
    })
}

/// The invocations on `agent` of `operation`, a method name or `tool:<tool>/<command path>`, or
/// of `kind`.
async fn invocations_of(
    deps: &EnvBasedTestDependencies,
    token: &TokenSecret,
    env: &Environment,
    agent: &OwnedAgentId,
    operation: Option<&str>,
    kind: Option<&InvocationKind>,
) -> anyhow::Result<Vec<InvocationSummary>> {
    Ok(invocation_client(deps, token)
        .await
        .list_invocations(
            &env.id.0,
            &agent.agent_id.0,
            operation,
            None,
            kind,
            None,
            None,
            None,
            None,
        )
        .await?
        .invocations)
}

/// The only invocation on `agent` of `operation` or of `kind`.
async fn only_invocation(
    deps: &EnvBasedTestDependencies,
    token: &TokenSecret,
    env: &Environment,
    agent: &OwnedAgentId,
    operation: Option<&str>,
    kind: Option<&InvocationKind>,
) -> anyhow::Result<OwnedInvocationId> {
    let found = invocations_of(deps, token, env, agent, operation, kind).await?;
    let [summary] = found.as_slice() else {
        anyhow::bail!("{} invocations of {operation:?} {kind:?}", found.len());
    };
    summary.invocation_id.parse().map_err(anyhow::Error::msg)
}

/// The number of invocations of the `streaming` tool's `no-stream` command on the agent.
async fn tool_invocations(
    deps: &EnvBasedTestDependencies,
    fixture: &HostedToolInvocation,
) -> anyhow::Result<usize> {
    Ok(invocations_of(
        deps,
        &fixture.user.token,
        &fixture.env,
        &fixture.agent,
        Some(&format!("tool:{STREAMING_TOOL}/{NO_STREAM}")),
        None,
    )
    .await?
    .len())
}

/// The retry receives no stream, so it refuses a method whose result contains a stream before it
/// sends anything, also when the request has no stream inputs.
#[test]
#[timeout("4m")]
async fn a_method_with_a_stream_result_needs_stream_result(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const METHOD: &str = "fail_stream_after_dropping_rpc";
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "golem_it_agent_sdk_rust_release")
        .store()
        .await?;
    let key = agent_key!("RustMethodFailure", "retry-stream-result");
    let agent = user.start_agent(&component.id, key.clone()).await?;
    let start = user
        .invocation(&component, METHOD)
        .target(key_target(&key)?)
        .input_record(vec![])
        .allow_streams()
        .fresh_attempt()
        .with_component_id()
        .build()?;
    let outcome = user.open_session(start).await?.collect().await?;
    assert!(
        matches!(outcome.terminal, SessionTerminal::Failed(_)),
        "the method fails after it drops a call: {:?}",
        outcome.terminal
    );
    let original = only_invocation(deps, &user.token, &env, &agent, Some(METHOD), None).await?;

    let refused = retry(deps, &env, &user.token, &original, &IdempotencyKey::fresh())
        .await
        .expect_err("the retry of a method with a stream result is refused");

    assert_refused(
        &refused,
        |error| matches!(error, RetryError::NeedsStreamResult { .. }),
        "the retry refuses a stream result",
    );
    assert_eq!(
        invocations_of(deps, &user.token, &env, &agent, Some(METHOD), None)
            .await?
            .len(),
        1,
        "the refused retry submits nothing"
    );
    Ok(())
}

/// The retry of a hosted tool refuses the key of the original, and with another key starts the
/// recorded command again on the agent, as a new invocation.
#[test]
#[timeout("4m")]
async fn a_hosted_tool_invocation_is_retried_on_its_agent(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = hosted_tool_invocation(deps).await?;

    let reused = retry(
        deps,
        &fixture.env,
        &fixture.user.token,
        &fixture.original,
        &fixture.key,
    )
    .await
    .expect_err("the key of the original would return the original");
    assert_refused(
        &reused,
        |error| matches!(error, RetryError::ReusesOriginalKey { .. }),
        "the retry refuses the key of the original",
    );
    assert_eq!(
        tool_invocations(deps, &fixture).await?,
        1,
        "the refused retry starts nothing"
    );

    let retried = retry(
        deps,
        &fixture.env,
        &fixture.user.token,
        &fixture.original,
        &IdempotencyKey::fresh(),
    )
    .await?;

    assert_ne!(retried.invocation_id, fixture.original.to_string());
    assert!(
        matches!(
            &retried.result,
            Some(InvocationOutcome::Tool(tool)) if matches!(tool.result, NativeToolResult::Success(_))
        ),
        "the retry runs the tool command again: {:?}",
        retried.result
    );
    assert_eq!(tool_invocations(deps, &fixture).await?, 2);
    Ok(())
}

/// The live agent client of a retry that deploys the environment again right after the retry
/// describes the tool, and waits until the executor runs the tool on the new deployment.
struct RedeployAfterDescribe<'a> {
    deps: &'a EnvBasedTestDependencies,
    fixture: &'a HostedToolInvocation,
    agents: AgentClientLive,
    /// The described revision, the new revision, and the tool invocations after the wait.
    redeployed: Mutex<Option<(u64, DeploymentRevision, usize)>>,
}

impl RedeployAfterDescribe<'_> {
    async fn redeploy(&self, described: u64) -> anyhow::Result<()> {
        let fixture = self.fixture;
        let current = fixture
            .user
            .deploy_environment_with(fixture.env.id, |deployment| {
                deployment
                    .retry_policy_defaults
                    .push(DeploymentRetryPolicyDefault {
                        name: "matches-nothing".to_string(),
                        priority: 0,
                        predicate: ApiPredicate::False(ApiPredicateFalse {}),
                        policy: ApiRetryPolicy::Never(ApiNeverPolicy {}),
                    });
            })
            .await?
            .revision;
        // The executor drops its cached tool deployment when the registry notifies it, after
        // the deployment returns.
        for _ in 0..100 {
            match self
                .agents
                .invoke_tool(
                    &fixture.env.id.0,
                    Some(&IdempotencyKey::fresh().value),
                    &no_stream_request(&fixture.agent, Some(current))?,
                )
                .await
            {
                Ok(_) => {
                    let after = tool_invocations(self.deps, fixture).await?;
                    *self.redeployed.lock().unwrap() = Some((described, current, after));
                    return Ok(());
                }
                Err(golem_client::Error::Item(error))
                    if error.code() == Some(error_code::DEPLOYMENT_REVISION_MISMATCH) =>
                {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Err(error) => return Err(error.into()),
            }
        }
        anyhow::bail!("the executor did not see deployment revision {current}")
    }
}

#[async_trait]
impl AgentClient for RedeployAfterDescribe<'_> {
    async fn get_agents_metadata(
        &self,
        environment_id: &Uuid,
        agent_type_name: &str,
        component_name: Option<&str>,
        filter: Option<&[String]>,
        cursor: Option<&str>,
        count: Option<u64>,
        precise: Option<bool>,
    ) -> Result<WorkersMetadataResponse, golem_client::Error<AgentError>> {
        self.agents
            .get_agents_metadata(
                environment_id,
                agent_type_name,
                component_name,
                filter,
                cursor,
                count,
                precise,
            )
            .await
    }

    async fn create_agent(
        &self,
        environment_id: &Uuid,
        agent_type_name: &str,
        idempotency_key: Option<&str>,
        value: &CreateAgentRequest,
    ) -> Result<AgentReference, golem_client::Error<AgentError>> {
        self.agents
            .create_agent(environment_id, agent_type_name, idempotency_key, value)
            .await
    }

    async fn upsert_agent(
        &self,
        environment_id: &Uuid,
        agent_type_name: &str,
        value: &AgentKeyRequest,
    ) -> Result<AgentReference, golem_client::Error<AgentError>> {
        self.agents
            .upsert_agent(environment_id, agent_type_name, value)
            .await
    }

    async fn lookup_agent(
        &self,
        environment_id: &Uuid,
        agent_type_name: &str,
        value: &AgentKeyRequest,
    ) -> Result<AgentReference, golem_client::Error<AgentError>> {
        self.agents
            .lookup_agent(environment_id, agent_type_name, value)
            .await
    }

    async fn find_agents_metadata(
        &self,
        environment_id: &Uuid,
        agent_type_name: &str,
        component_name: Option<&str>,
        value: &WorkersMetadataRequest,
    ) -> Result<WorkersMetadataResponse, golem_client::Error<AgentError>> {
        self.agents
            .find_agents_metadata(environment_id, agent_type_name, component_name, value)
            .await
    }

    async fn invoke_agent(
        &self,
        environment_id: &Uuid,
        agent_type_name: &str,
        idempotency_key: Option<&str>,
        value: &AgentInvocationRequest,
    ) -> Result<AgentInvocationResult, golem_client::Error<AgentError>> {
        self.agents
            .invoke_agent(environment_id, agent_type_name, idempotency_key, value)
            .await
    }

    async fn invoke_tool(
        &self,
        environment_id: &Uuid,
        idempotency_key: Option<&str>,
        value: &NativeToolInvocationRequest,
    ) -> Result<NativeToolInvocationResponse, golem_client::Error<AgentError>> {
        self.agents
            .invoke_tool(environment_id, idempotency_key, value)
            .await
    }

    async fn describe_tool(
        &self,
        environment_id: &Uuid,
        value: &NativeToolDescribeRequest,
    ) -> Result<NativeToolDefinition, golem_client::Error<AgentError>> {
        let described = self.agents.describe_tool(environment_id, value).await?;
        self.redeploy(described.deployment_revision)
            .await
            .expect("the environment deploys again");
        Ok(described)
    }
}

/// The retry runs the tool on the deployment that it described: a deployment between the
/// description and the admission refuses the retry, so the retry does not run a command that the
/// new deployment can implement otherwise, or with files.
#[test]
#[timeout("4m")]
async fn a_deployment_after_the_description_refuses_the_hosted_tool_retry(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = hosted_tool_invocation(deps).await?;
    let agents = RedeployAfterDescribe {
        deps,
        fixture: &fixture,
        agents: deps
            .worker_service()
            .agent_http_client(&fixture.user.token)
            .await,
        redeployed: Mutex::new(None),
    };

    let refused = retry_with(
        deps,
        &fixture.env,
        &fixture.user.token,
        &agents,
        &fixture.original,
        &IdempotencyKey::fresh(),
    )
    .await
    .expect_err("the deployment changed after the description");

    let (described, current, after) = agents
        .redeployed
        .lock()
        .unwrap()
        .take()
        .ok_or_else(|| anyhow::anyhow!("the retry describes the tool"))?;
    assert!(
        current.get() > described,
        "the deployment changed: {described} -> {current}"
    );
    let refusal = refused
        .downcast_ref::<ServiceError>()
        .and_then(|error| match &error.kind {
            golem_cli::error::service::ServiceErrorKind::ErrorResponse(response) => {
                Some((response.status_code, response.code.clone()))
            }
            _ => None,
        });
    assert_eq!(
        refusal,
        Some((
            409,
            Some(error_code::DEPLOYMENT_REVISION_MISMATCH.to_string())
        )),
        "the retry is refused as a revision mismatch: {refused:?}"
    );
    assert_eq!(
        tool_invocations(deps, &fixture).await?,
        after,
        "the refused retry starts nothing"
    );
    Ok(())
}

/// The start of a tool that provisions files must be decided as `invoke-tool-with-files`, which
/// does not exist yet, so the server refuses the retry of such a tool before it accepts it.
#[test]
#[timeout("4m")]
async fn a_tool_with_provisioned_files_is_not_retried(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = hosted_tool_invocation(deps).await?;
    let file = IFSEntry {
        source_path: PathBuf::from("initial-file-system/files/foo.txt"),
        target_path: CanonicalFilePath::from_abs_str("/config/foo.txt")
            .map_err(anyhow::Error::msg)?,
        permissions: AgentFilePermissions::ReadOnly,
    };
    let (_archive_dir, archive) =
        build_ifs_archive(deps.component_directory(), std::slice::from_ref(&file)).await?;
    let update = ComponentUpdate {
        tool_deployment_config_updates: Some(BTreeMap::from([(
            STREAMING_TOOL.try_into().map_err(anyhow::Error::msg)?,
            ToolDeploymentConfigUpdate {
                tool: None,
                provision: Some(ToolProvisionConfigUpdate {
                    config: None,
                    env: None,
                    plugin_updates: Vec::new(),
                    files_to_add_or_update: BTreeMap::from([(
                        ArchiveFilePath(file.target_path.clone()),
                        AgentFileOptions {
                            target_path: AgentFilePath(file.target_path.clone()),
                            permissions: file.permissions,
                        },
                    )]),
                    files_to_remove: Vec::new(),
                    file_permission_updates: BTreeMap::new(),
                }),
                binding: None,
                initial_permissions: None,
                components: None,
                agents: None,
            },
        )])),
        ..component_update(fixture.provider.revision)
    };
    fixture
        .user
        .registry_service_client()
        .await
        .update_component(
            &fixture.provider.id.0,
            &update,
            None::<Vec<u8>>,
            Some(tokio::fs::read(&archive).await?),
        )
        .await?;
    fixture.user.deploy_environment(fixture.env.id).await?;

    // The executor drops its cached tool deployment when the registry notifies it, after the
    // deployment returns, so an early retry can still run the tool without the file.
    let mut refused = None;
    for _ in 0..100 {
        match retry(
            deps,
            &fixture.env,
            &fixture.user.token,
            &fixture.original,
            &IdempotencyKey::fresh(),
        )
        .await
        {
            Err(error) => {
                refused = Some(error);
                break;
            }
            Ok(_) => tokio::time::sleep(std::time::Duration::from_millis(200)).await,
        }
    }
    let refused = refused.ok_or_else(|| anyhow::anyhow!("the retry was never refused"))?;
    let before = tool_invocations(deps, &fixture).await?;
    let again = retry(
        deps,
        &fixture.env,
        &fixture.user.token,
        &fixture.original,
        &IdempotencyKey::fresh(),
    )
    .await
    .expect_err("the retry of a tool with provisioned files is refused");

    for error in [&refused, &again] {
        assert!(
            matches!(
                error.downcast_ref::<RetryError>(),
                Some(RetryError::ReadsToolFiles { tool_name }) if tool_name == STREAMING_TOOL
            ),
            "the retry refuses a tool that provisions files: {error:?}"
        );
    }
    assert_eq!(
        tool_invocations(deps, &fixture).await?,
        before,
        "the refused retry starts nothing"
    );
    Ok(())
}

/// The record keeps no stdin bytes, so the retry of a tool invocation that read stdin is refused
/// before it sends anything.
#[test]
#[timeout("4m")]
async fn a_tool_invocation_fed_by_stdin_is_not_retried(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    refused_retry_of_a_session_start(
        deps,
        Some(b"stdin-fed".to_vec()),
        false,
        |error| matches!(error, RetryError::NeedsStreamInput { .. }),
        "the retry refuses a tool invocation that read stdin",
    )
    .await
}

/// A retry cannot attach output streams, so the retry of a tool invocation whose stdout was
/// attached is refused before it sends anything, without stdin in play.
#[test]
#[timeout("4m")]
async fn a_tool_invocation_with_attached_stdout_is_not_retried(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    refused_retry_of_a_session_start(
        deps,
        None,
        true,
        |error| matches!(error, RetryError::NeedsStreamOutput { .. }),
        "the retry refuses a tool invocation with attached stdout",
    )
    .await
}

/// Runs the `optional-streams` command as an invocation session with the given attachments,
/// then checks that its retry is refused as `expected` and starts nothing.
async fn refused_retry_of_a_session_start(
    deps: &EnvBasedTestDependencies,
    stdin: Option<Vec<u8>>,
    stdout: bool,
    expected: fn(&RetryError) -> bool,
    what: &str,
) -> anyhow::Result<()> {
    let fixture = hosted_tool_invocation(deps).await?;
    let (original, _) = run_tool_session(
        deps,
        fixture.env.id,
        &fixture.user.token,
        PublicClientMessage::ToolStart {
            attempt_id: Uuid::new_v4(),
            application: fixture.app.name.to_string(),
            environment: fixture.env.name.to_string(),
            idempotency_key: IdempotencyKey::fresh().value,
            tool_name: STREAMING_TOOL.to_string(),
            command_path: vec![OPTIONAL_STREAMS.to_string()],
            target: PublicNativeToolTarget::Agent {
                agent_id: fixture.agent.agent_id,
                expected_fingerprint: None,
            },
            input: Box::new(public_empty_input()?),
            stdin: stdin.is_some(),
            stdout,
            stderr: false,
            env_overlay: BTreeMap::new(),
            expected_deployment_revision: None,
            refuse_provisioned_files: false,
            version: INVOCATION_SESSION_VERSION,
        },
        stdin,
    )
    .await?;
    let operation = format!("tool:{STREAMING_TOOL}/{OPTIONAL_STREAMS}");
    let count = async || {
        anyhow::Ok(
            invocations_of(
                deps,
                &fixture.user.token,
                &fixture.env,
                &fixture.agent,
                Some(&operation),
                None,
            )
            .await?
            .len(),
        )
    };
    let before = count().await?;

    let refused = retry(
        deps,
        &fixture.env,
        &fixture.user.token,
        &original,
        &IdempotencyKey::fresh(),
    )
    .await
    .expect_err("the retry is refused");

    assert_refused(&refused, expected, what);
    assert_eq!(count().await?, before, "the refused retry starts nothing");
    Ok(())
}

/// The retry runs the tool with the environment overlay of the original, so a result that
/// depends on the overlay is the same.
#[test]
#[timeout("4m")]
async fn a_tool_retry_keeps_the_env_overlay_of_the_original(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = HostedProbe::deploy(deps).await?;
    let input = ExternalTypedSchemaValue::try_from(empty_input()?).map_err(anyhow::Error::msg)?;
    let response = deps
        .worker_service()
        .agent_http_client(&fixture.user.token)
        .await
        .invoke_tool(
            &fixture.env.id.0,
            Some(&IdempotencyKey::fresh().value),
            &NativeToolInvocationRequest {
                agent_id: Some(fixture.agent.as_uuid()),
                tool_name: PROBE.to_string(),
                command_path: vec![OBSERVE.to_string()],
                input: Some(input),
                mode: NativeToolInvocationMode::Await,
                schedule_at: None,
                expected_fingerprint: None,
                expected_deployment_revision: None,
                refuse_provisioned_files: None,
                env_overlay: Some(std::collections::HashMap::from([(
                    "COLUMNS".to_string(),
                    "132".to_string(),
                )])),
            },
        )
        .await?;
    let original: OwnedInvocationId = response.invocation_id.parse().map_err(anyhow::Error::msg)?;

    let retried = retry(
        deps,
        &fixture.env,
        &fixture.user.token,
        &original,
        &IdempotencyKey::fresh(),
    )
    .await?;

    let Some(InvocationOutcome::Tool(tool)) = retried.result else {
        anyhow::bail!("the retry has a tool result: {:?}", retried.result);
    };
    let expected = EnvOverlayObservation {
        term: Some(OWNER_TERM.to_string()),
        columns: Some("132".to_string()),
        lines: None,
        golem_agent_id: Some(fixture.agent.to_string()),
    };
    assert_eq!(rest_observation(response.result)?, expected);
    assert_eq!(rest_observation(Some(tool.result))?, expected);
    Ok(())
}

/// Reverts the last invocation of `agent`.
async fn revert_last_invocation(
    user: &TestUserContext<EnvBasedTestDependencies>,
    agent: &OwnedAgentId,
) -> anyhow::Result<()> {
    user.revert(
        agent,
        RevertWorkerTarget::RevertLastInvocations(RevertLastInvocations {
            number_of_invocations: 1,
        }),
    )
    .await
}

/// The number of `AgentInvocationStarted` entries of `invocation` in the oplog of `agent`.
async fn starts_of(
    user: &TestUserContext<EnvBasedTestDependencies>,
    agent: &OwnedAgentId,
    invocation: &OwnedInvocationId,
) -> anyhow::Result<usize> {
    Ok(user
        .get_oplog(agent, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(params)
                if params.invocation_id == invocation.id())
        })
        .count())
}

/// A run of the probe's `observe` command with the env overlay `COLUMNS=columns`.
fn observe_request(
    fixture: &HostedProbe,
    columns: &str,
) -> anyhow::Result<NativeToolInvocationRequest> {
    Ok(NativeToolInvocationRequest {
        agent_id: Some(fixture.agent.as_uuid()),
        tool_name: PROBE.to_string(),
        command_path: vec![OBSERVE.to_string()],
        input: Some(
            ExternalTypedSchemaValue::try_from(empty_input()?).map_err(anyhow::Error::msg)?,
        ),
        mode: NativeToolInvocationMode::Await,
        schedule_at: None,
        expected_fingerprint: None,
        expected_deployment_revision: None,
        refuse_provisioned_files: None,
        env_overlay: Some(std::collections::HashMap::from([(
            "COLUMNS".to_string(),
            columns.to_string(),
        )])),
    })
}

/// A revert drops attempt A of a hosted tool invocation, and its key starts attempt B with the
/// same invocation ID and another env overlay. The retry runs with the overlay of B.
#[test]
#[timeout("4m")]
async fn a_hosted_tool_retry_after_a_revert_keeps_the_overlay_that_survived(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = HostedProbe::deploy(deps).await?;
    let agent = OwnedAgentId::new(fixture.env.id, &fixture.agent);
    let agents = deps
        .worker_service()
        .agent_http_client(&fixture.user.token)
        .await;
    let key = IdempotencyKey::fresh();
    let a = agents
        .invoke_tool(
            &fixture.env.id.0,
            Some(&key.value),
            &observe_request(&fixture, "80")?,
        )
        .await?;
    revert_last_invocation(&fixture.user, &agent).await?;
    let b = agents
        .invoke_tool(
            &fixture.env.id.0,
            Some(&key.value),
            &observe_request(&fixture, "132")?,
        )
        .await?;
    let original: OwnedInvocationId = b.invocation_id.parse().map_err(anyhow::Error::msg)?;
    assert_eq!(
        a.invocation_id, b.invocation_id,
        "the key gives attempt B the ID of the reverted attempt A"
    );
    assert_eq!(starts_of(&fixture.user, &agent, &original).await?, 2);

    let retried = retry(
        deps,
        &fixture.env,
        &fixture.user.token,
        &original,
        &IdempotencyKey::fresh(),
    )
    .await?;

    let Some(InvocationOutcome::Tool(tool)) = retried.result else {
        anyhow::bail!("the retry has a tool result: {:?}", retried.result);
    };
    assert_eq!(
        rest_observation(Some(tool.result))?.columns.as_deref(),
        Some("132"),
        "the retry runs with the overlay of the attempt that survived, not of the reverted one"
    );
    Ok(())
}

/// A revert drops attempt A of a hosted tool invocation, which read no stdin, and its key starts
/// attempt B with the same invocation ID and stdin attached. The retry is refused for the stdin of
/// B and starts nothing.
#[test]
#[timeout("4m")]
async fn a_hosted_tool_retry_after_a_revert_refuses_the_stdin_of_the_attempt_that_survived(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = hosted_tool_invocation(deps).await?;
    let key = IdempotencyKey::fresh();
    let start = |stdin: bool| -> anyhow::Result<PublicClientMessage> {
        Ok(PublicClientMessage::ToolStart {
            attempt_id: Uuid::new_v4(),
            application: fixture.app.name.to_string(),
            environment: fixture.env.name.to_string(),
            idempotency_key: key.value.clone(),
            tool_name: STREAMING_TOOL.to_string(),
            command_path: vec![OPTIONAL_STREAMS.to_string()],
            target: PublicNativeToolTarget::Agent {
                agent_id: fixture.agent.agent_id,
                expected_fingerprint: None,
            },
            input: Box::new(public_empty_input()?),
            stdin,
            stdout: false,
            stderr: false,
            env_overlay: BTreeMap::new(),
            expected_deployment_revision: None,
            refuse_provisioned_files: false,
            version: INVOCATION_SESSION_VERSION,
        })
    };
    let (a, _) = run_tool_session(
        deps,
        fixture.env.id,
        &fixture.user.token,
        start(false)?,
        None,
    )
    .await?;
    revert_last_invocation(&fixture.user, &fixture.agent).await?;
    let (original, _) = run_tool_session(
        deps,
        fixture.env.id,
        &fixture.user.token,
        start(true)?,
        Some(b"stdin-fed".to_vec()),
    )
    .await?;
    assert_eq!(
        a, original,
        "the key gives attempt B the ID of the reverted attempt A"
    );
    assert_eq!(
        starts_of(&fixture.user, &fixture.agent, &original).await?,
        2
    );
    let operation = format!("tool:{STREAMING_TOOL}/{OPTIONAL_STREAMS}");
    let count = async || {
        anyhow::Ok(
            invocations_of(
                deps,
                &fixture.user.token,
                &fixture.env,
                &fixture.agent,
                Some(&operation),
                None,
            )
            .await?
            .len(),
        )
    };
    let before = count().await?;

    let refused = retry(
        deps,
        &fixture.env,
        &fixture.user.token,
        &original,
        &IdempotencyKey::fresh(),
    )
    .await
    .expect_err("the stdin of the attempt that survived refuses the retry");

    assert_refused(
        &refused,
        |error| matches!(error, RetryError::NeedsStreamInput { .. }),
        "the retry reads the attempt that survived, which read stdin",
    );
    assert_eq!(count().await?, before, "the refused retry starts nothing");
    Ok(())
}

/// Asserts that `refused` is the retry error `expected`.
fn assert_refused(refused: &anyhow::Error, expected: fn(&RetryError) -> bool, what: &str) {
    assert!(
        refused.downcast_ref::<RetryError>().is_some_and(expected),
        "{what}: {refused:?}"
    );
}

/// The record keeps a permission card only as a placeholder, so the retry of a request that
/// carried one is refused before it sends anything.
#[test]
#[timeout("4m")]
async fn a_request_with_a_card_needs_cards(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "golem_it_agent_sdk_rust_release")
        .grant(
            "CapabilityEchoAgent",
            ["derive", "inspect"].map(|verb| {
                parse_polymorphic_permission(&format!(
                    "card({}) @ * : {verb} : *",
                    user.account_email
                ))
                .expect("valid permission")
            }),
        )
        .store()
        .await?;
    let sender = agent_key!("CapabilityEchoAgent", "retry-card");
    user.start_agent(&component.id, sender.clone()).await?;
    let accepted = user
        .invoke_and_await_typed::<Result<bool, String>>(
            &component,
            &sender,
            "send_card",
            data_value!(CARD_RECEIVER.to_string()),
        )
        .await?
        .map_err(anyhow::Error::msg)?;
    assert!(accepted, "the receiver accepts the card");
    let receiver = lookup_keyed_agent(
        &user,
        &component,
        &agent_key!("CapabilityRpcReceiver", CARD_RECEIVER),
    )
    .await?;
    let original = only_invocation(
        deps,
        &user.token,
        &env,
        &receiver,
        Some("accept_card"),
        None,
    )
    .await?;

    let refused = retry(deps, &env, &user.token, &original, &IdempotencyKey::fresh())
        .await
        .expect_err("a request with a card is not retried");

    assert_refused(
        &refused,
        |error| matches!(error, RetryError::NeedsCards { .. }),
        "the retry refuses a request with a card",
    );
    assert_eq!(
        invocations_of(
            deps,
            &user.token,
            &env,
            &receiver,
            Some("accept_card"),
            None
        )
        .await?
        .len(),
        1,
        "the refused retry submits nothing"
    );
    Ok(())
}

/// The record keeps a quota token only as a placeholder, so the retry of a request that carried
/// one is refused before it sends anything.
#[test]
#[timeout("8m")]
async fn a_request_with_a_quota_token_needs_host_values(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    provision_rate_resource(
        &user.registry_service_client().await,
        &env.id.0,
        QUOTA_RESOURCE,
        4,
        4,
        TimePeriod::Hour,
        EnforcementAction::Throttle,
    )
    .await?;
    let calls = CallCounter::start().await?;
    let component = user
        .component(&env.id, "golem_it_agent_sdk_rust_release")
        .store()
        .await?;
    let sender = agent_key!("QuotaRpcSender", "retry-quota");
    user.start_agent(&component.id, sender.clone()).await?;
    user.invoke_agent(
        &component,
        &sender,
        "split_and_loop",
        data_value!(
            QUOTA_RESOURCE.to_string(),
            4u64,
            2u64,
            "localhost".to_string(),
            calls.port(),
            2u64
        ),
    )
    .await?;
    calls.wait_for(4, CALL_TIMEOUT).await?;
    let receiver = lookup_keyed_agent(
        &user,
        &component,
        &agent_key!("QuotaRpcReceiver", "retry-quota-receiver"),
    )
    .await?;
    user.wait_for_statuses(
        &receiver,
        &[AgentStatus::Idle, AgentStatus::Suspended],
        CALL_TIMEOUT,
    )
    .await?;
    let original =
        only_invocation(deps, &user.token, &env, &receiver, Some(QUOTA_METHOD), None).await?;

    let refused = retry(deps, &env, &user.token, &original, &IdempotencyKey::fresh())
        .await
        .expect_err("a request with a quota token is not retried");

    assert_refused(
        &refused,
        |error| matches!(error, RetryError::NeedsHostValues { .. }),
        "the retry refuses a request with a quota token",
    );
    assert_eq!(
        invocations_of(deps, &user.token, &env, &receiver, Some(QUOTA_METHOD), None)
            .await?
            .len(),
        1,
        "the refused retry submits nothing"
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn the_constructor_run_is_not_retried(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let failed = failed_invocation(deps, "retry-constructor").await?;
    let constructor = only_invocation(
        deps,
        &failed.user.token,
        &failed.env,
        &failed.agent,
        None,
        Some(&InvocationKind::Constructor),
    )
    .await?;

    let refused = retry(
        deps,
        &failed.env,
        &failed.user.token,
        &constructor,
        &IdempotencyKey::fresh(),
    )
    .await
    .expect_err("the constructor run is not retried");

    assert_refused(
        &refused,
        |error| matches!(error, RetryError::Constructor),
        "the retry refuses the constructor run",
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn an_unfinished_invocation_is_not_retried(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let failed = failed_invocation(deps, "retry-unfinished").await?;
    let scheduled = deps
        .worker_service()
        .agent_http_client(&failed.user.token)
        .await
        .invoke_agent(
            &failed.env.id.0,
            "RustMethodFailure",
            Some(&IdempotencyKey::fresh().value),
            &AgentInvocationRequest {
                agent_id: Some(failed.agent.agent_id.0),
                parameters: None,
                method: "fail_once".to_string(),
                method_parameters: ExternalSchemaValue::try_from(SchemaValue::Record {
                    fields: vec![SchemaValue::S64(FAIL_ONCE_VALUE)],
                })
                .map_err(anyhow::Error::msg)?,
                mode: AgentInvocationMode::Schedule,
                schedule_at: Some(jiff::Timestamp::now() + SCHEDULED_LATER),
                expected_fingerprint: None,
            },
        )
        .await?;
    let scheduled = OwnedInvocationId::new(
        AgentId(scheduled.agent_id),
        InvocationId(scheduled.idempotency_key),
    );
    let before = fail_once_invocations(deps, &failed).await?;

    let refused = retry(
        deps,
        &failed.env,
        &failed.user.token,
        &scheduled,
        &IdempotencyKey::fresh(),
    )
    .await
    .expect_err("a scheduled invocation is not retried");

    assert_refused(
        &refused,
        |error| matches!(error, RetryError::NotFinished { .. }),
        "the retry refuses an invocation that did not finish",
    );
    assert_eq!(
        fail_once_invocations(deps, &failed).await?,
        before,
        "the refused retry submits nothing"
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn a_standalone_tool_invocation_is_not_retried(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let standalone: OwnedInvocationId = format!("tool:{STREAMING_TOOL}.{}", Uuid::new_v4())
        .parse()
        .map_err(anyhow::Error::msg)?;

    let refused = retry(
        deps,
        &env,
        &user.token,
        &standalone,
        &IdempotencyKey::fresh(),
    )
    .await
    .expect_err("a standalone tool invocation is not retried");

    assert_refused(
        &refused,
        |error| matches!(error, RetryError::StandaloneTool),
        "the retry refuses a standalone tool invocation",
    );
    Ok(())
}

/// The number of `fail_once` invocations on the agent of `failed`.
async fn fail_once_invocations(
    deps: &EnvBasedTestDependencies,
    failed: &FailedInvocation,
) -> anyhow::Result<usize> {
    Ok(invocations_of(
        deps,
        &failed.user.token,
        &failed.env,
        &failed.agent,
        Some("fail_once"),
        None,
    )
    .await?
    .len())
}

#[test]
#[timeout("4m")]
async fn a_retrier_without_invoke_is_denied_and_retries_under_its_own_authority(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let failed = failed_invocation(deps, "retry-authority").await?;
    let retrier = deps.user().await?;
    let prefix = env_path(&failed.user, &failed.env);
    let email = retrier.account_email.as_str();
    share_permissions(
        &failed.user,
        &retrier,
        "retry-without-invoke",
        vec![
            format!("environment({prefix}) @ {email} : view :"),
            format!("environment({prefix}) @ {email} : view-deployment :"),
            format!("environment({prefix}) @ {email} : view-agent-types :"),
            format!("component({prefix}/*) @ {email} : view : *"),
            format!("agent({prefix}/*/*) @ {email} : view : *"),
            format!(
                "oplog({prefix}/{}/{}) @ {email} : read : *",
                failed.component.component_name.0, failed.agent.agent_id
            ),
        ],
    )
    .await?;
    let owner_invocations = invocation_client(deps, &failed.user.token).await;
    let invocations_of_agent = async || -> anyhow::Result<usize> {
        Ok(owner_invocations
            .list_invocations(
                &failed.env.id.0,
                &failed.agent.agent_id.0,
                Some("fail_once"),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await?
            .invocations
            .len())
    };

    let denied = retry(
        deps,
        &failed.env,
        &retrier.token,
        &failed.original,
        &IdempotencyKey::fresh(),
    )
    .await
    .expect_err("a retrier without `agent : invoke` is denied");

    let status = denied
        .downcast_ref::<ServiceError>()
        .and_then(|error| match &error.kind {
            golem_cli::error::service::ServiceErrorKind::ErrorResponse(response) => {
                Some(response.status_code)
            }
            _ => None,
        });
    assert!(
        matches!(status, Some(403 | 404)),
        "the invoke is denied: {denied:?}"
    );
    assert_eq!(
        invocations_of_agent().await?,
        1,
        "the denied retry submits nothing"
    );

    share_permissions(
        &failed.user,
        &retrier,
        "retry-with-invoke",
        vec![format!("agent({prefix}/*/*) @ {email} : invoke : *")],
    )
    .await?;
    let retried = retry(
        deps,
        &failed.env,
        &retrier.token,
        &failed.original,
        &IdempotencyKey::fresh(),
    )
    .await?;

    assert_eq!(method_result(&retried)?, FAIL_ONCE_VALUE);
    let original = owner_invocations
        .get_invocation(&failed.env.id.0, &failed.original.to_string(), None)
        .await?;
    let new = owner_invocations
        .get_invocation(&failed.env.id.0, &retried.invocation_id, None)
        .await?;
    assert!(
        original.caller.is_some() && new.caller.is_some() && original.caller != new.caller,
        "the retry runs under the retrier's authority, not the original caller's: {:?} and {:?}",
        original.caller,
        new.caller
    );
    Ok(())
}

/// The retry checks the result of the method with a read of the agent type, which needs
/// `environment : view-deployment`. Without it, the retry stops before it sends anything, also
/// for a retrier that may invoke the method: the check is never skipped.
#[test]
#[timeout("4m")]
async fn a_retrier_that_cannot_read_the_agent_type_is_stopped(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let failed = failed_invocation(deps, "retry-agent-type").await?;
    let retrier = deps.user().await?;
    let prefix = env_path(&failed.user, &failed.env);
    let email = retrier.account_email.as_str();
    share_permissions(
        &failed.user,
        &retrier,
        "retry-without-deployment",
        vec![
            format!("environment({prefix}) @ {email} : view :"),
            format!("environment({prefix}) @ {email} : view-agent-types :"),
            format!("component({prefix}/*) @ {email} : view : *"),
            format!("agent({prefix}/*/*) @ {email} : view : *"),
            format!("agent({prefix}/*/*) @ {email} : invoke : *"),
            format!(
                "oplog({prefix}/{}/{}) @ {email} : read : *",
                failed.component.component_name.0, failed.agent.agent_id
            ),
        ],
    )
    .await?;
    let invocations_of_agent = async || -> anyhow::Result<usize> {
        Ok(invocations_of(
            deps,
            &failed.user.token,
            &failed.env,
            &failed.agent,
            Some("fail_once"),
            None,
        )
        .await?
        .len())
    };

    let stopped = retry(
        deps,
        &failed.env,
        &retrier.token,
        &failed.original,
        &IdempotencyKey::fresh(),
    )
    .await
    .expect_err("a retrier that cannot read the agent type is stopped");

    assert!(
        stopped.downcast_ref::<ServiceError>().is_some(),
        "the read of the agent type fails: {stopped:?}"
    );
    assert_eq!(
        invocations_of_agent().await?,
        1,
        "the stopped retry submits nothing"
    );

    share_permissions(
        &failed.user,
        &retrier,
        "retry-with-deployment",
        vec![format!(
            "environment({prefix}) @ {email} : view-deployment :"
        )],
    )
    .await?;
    let retried = retry(
        deps,
        &failed.env,
        &retrier.token,
        &failed.original,
        &IdempotencyKey::fresh(),
    )
    .await?;
    assert_eq!(method_result(&retried)?, FAIL_ONCE_VALUE);
    Ok(())
}
