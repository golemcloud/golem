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

//! The runtime REST API on `/v1/runtime/envs/{env}/...` addresses agents by key or by ID:
//! creating, upserting, looking up, listing and invoking agents, the idempotency of create,
//! expected fingerprints, the type tag of agent IDs, and the authorization of the management
//! endpoints of one agent.

use anyhow::{Context, anyhow};
use golem_api_grpc::proto::golem::worker::v1::worker_service_client::WorkerServiceClient;
use golem_api_grpc::proto::golem::worker::v1::{InvokeAgentRequest, invoke_agent_response};
use golem_client::api::{
    AgentClient, AgentClientLive, RegistryServiceClient, WorkerClient, WorkerClientLive,
};
use golem_client::model::{
    AgentInvocationMode, AgentInvocationRequest, AgentInvocationResult, AgentKeyRequest,
    AgentReference, CompleteParameters, ComponentDto, ForkWorkerRequest, UpdateWorkerRequest,
    WorkersMetadataRequest,
};
use golem_common::base_model::type_id::TypeId;
use golem_common::base_model::worker::{
    AgentUpdateMode, RevertLastInvocations, RevertWorkerTarget,
};
use golem_common::model::agent::{AgentTypeName, OwnedAgentId, ParsedAgentKey};
use golem_common::model::api::error_code;
use golem_common::model::oplog::{OplogIndex, PublicAgentInvocation, PublicOplogEntry};
use golem_common::model::{AgentId, IdempotencyKey, Pod, RoutingTable};
use golem_common::schema::{ExternalSchemaValue, SchemaValue};
use golem_common::{agent_key, data_value};
use golem_service_base::model::auth::AuthCtx;
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::invocation_session::{id_target, proto_agent_key};
use golem_test_framework::dsl::{TestDsl, TestDslExtended, poll_until, within};
use golem_test_framework::oplog::OplogView;
use integration_tests::agents::{agent_type_id, keyed_agent_id};
use pretty_assertions::assert_eq;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::ops::Range;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use uuid::Uuid;

inherit_test_dep!(EnvBasedTestDependencies);

type User = TestUserContext<EnvBasedTestDependencies>;

/// How long the redeployed component may take to reach the executor that owns the probe keys.
const READINESS_TIMEOUT: Duration = Duration::from_secs(30);
const READINESS_POLL: Duration = Duration::from_millis(100);
/// The number of candidate keys searched for keys owned by one executor.
const PROBE_CANDIDATES: Range<u32> = 0..10_000;

/// A user with the `it_agent_counters_release` component in a new environment, and the clients
/// of the runtime agent API.
struct Counters {
    user: User,
    component: ComponentDto,
    rest: Rest,
    agents: AgentClientLive,
    workers: WorkerClientLive,
}

impl Counters {
    async fn new(deps: &EnvBasedTestDependencies) -> anyhow::Result<Self> {
        let user = deps.user().await?;
        let (_, env) = user.app_and_env().await?;
        let component = user
            .component(&env.id, "it_agent_counters_release")
            .name("it:agent-counters")
            .store()
            .await?;
        Ok(Self {
            rest: Rest::new(&user, &component),
            agents: agent_client(&user).await,
            workers: worker_client(&user).await,
            user,
            component,
        })
    }

    fn environment(&self) -> Uuid {
        self.component.environment_id.0
    }
}

async fn agent_client(user: &User) -> AgentClientLive {
    user.deps
        .worker_service()
        .agent_http_client(&user.token)
        .await
}

async fn worker_client(user: &User) -> WorkerClientLive {
    user.deps
        .worker_service()
        .worker_http_client(&user.token)
        .await
}

async fn type_id(user: &User, component: &ComponentDto, name: &str) -> anyhow::Result<TypeId> {
    agent_type_id(user, component, &AgentTypeName(name.into())).await
}

fn parameters(key: &ParsedAgentKey) -> anyhow::Result<ExternalSchemaValue> {
    ExternalSchemaValue::try_from(key.parameters.value().clone()).map_err(anyhow::Error::msg)
}

fn key_request(key: &ParsedAgentKey) -> anyhow::Result<AgentKeyRequest> {
    Ok(AgentKeyRequest {
        parameters: parameters(key)?,
    })
}

fn no_parameters() -> anyhow::Result<ExternalSchemaValue> {
    ExternalSchemaValue::try_from(data_value!().into_parts().1).map_err(anyhow::Error::msg)
}

fn invocation(
    agent_id: Option<Uuid>,
    key: Option<&ParsedAgentKey>,
    method: &str,
    expected_fingerprint: Option<Uuid>,
) -> anyhow::Result<AgentInvocationRequest> {
    Ok(AgentInvocationRequest {
        agent_id,
        parameters: key.map(parameters).transpose()?,
        method: method.into(),
        method_parameters: no_parameters()?,
        mode: AgentInvocationMode::Await,
        schedule_at: None,
        expected_fingerprint,
    })
}

fn returned(result: &AgentInvocationResult) -> Option<SchemaValue> {
    result
        .result
        .clone()
        .map(|value| value.into_inner().into_parts().1)
}

/// The `u32` that an invocation returned. Fails when it returned anything else.
fn returned_u32(result: &AgentInvocationResult) -> anyhow::Result<u32> {
    match returned(result) {
        Some(SchemaValue::U32(value)) => Ok(value),
        other => Err(anyhow!("expected a returned u32, got {other:?}")),
    }
}

/// Fails when a response of the agent API carries a component ID anywhere in its JSON.
fn assert_no_component_id(value: &Value, context: &str) {
    match value {
        Value::Object(fields) => {
            for (name, field) in fields {
                assert!(
                    name != "componentId" && name != "component_id",
                    "{context}: the response has a component ID: {value}"
                );
                assert_no_component_id(field, context);
            }
        }
        Value::Array(items) => items
            .iter()
            .for_each(|item| assert_no_component_id(item, context)),
        _ => {}
    }
}

/// A response of the runtime REST API. A body that is not JSON is a JSON string.
struct RestResponse {
    status: StatusCode,
    body: Value,
}

/// Raw JSON requests to the runtime REST API of one environment. Every response is checked to
/// carry no component ID.
struct Rest {
    client: reqwest::Client,
    base: String,
    token: String,
}

impl Rest {
    fn new(user: &User, component: &ComponentDto) -> Self {
        let worker_service = user.deps.worker_service();
        Self {
            client: reqwest::Client::new(),
            base: format!(
                "http://{}:{}/v1/runtime/envs/{}",
                worker_service.http_host(),
                worker_service.http_port(),
                component.environment_id.0
            ),
            token: user.token.secret().to_string(),
        }
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        idempotency_key: Option<&str>,
    ) -> anyhow::Result<RestResponse> {
        let mut request = self
            .client
            .request(method.clone(), format!("{}{path}", self.base))
            .bearer_auth(&self.token);
        if let Some(key) = idempotency_key {
            request = request.header("Idempotency-Key", key);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await?;
        let status = response.status();
        let bytes = response.bytes().await?;
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
        };
        assert_no_component_id(&body, &format!("{method} {path}"));
        Ok(RestResponse { status, body })
    }

    async fn create(
        &self,
        key: &ParsedAgentKey,
        keyed: bool,
        owner: &str,
        idempotency_key: Option<&str>,
    ) -> anyhow::Result<RestResponse> {
        self.send(
            Method::POST,
            &format!("/agent-types/{}/agents", key.agent_type),
            Some(json!({
                "parameters": serde_json::to_value(parameters(key)?)?,
                "keyed": keyed,
                "env": { "OWNER": owner },
            })),
            idempotency_key,
        )
        .await
    }
}

fn agent_id_of(body: &Value) -> anyhow::Result<Uuid> {
    Ok(body["agentId"]
        .as_str()
        .ok_or_else(|| anyhow!("the response has no agent ID: {body}"))?
        .parse()?)
}

fn status<T, E: golem_client::ErrorInfo>(result: &Result<T, golem_client::Error<E>>) -> u16 {
    match result {
        Ok(_) => 200,
        Err(error) => error.status_code().unwrap_or(0),
    }
}

/// The constructor runs and the method invocations that the agent's oplog records.
struct StartedInvocations {
    constructors: usize,
    methods: Vec<String>,
}

impl StartedInvocations {
    async fn of(user: &User, agent_id: &OwnedAgentId) -> anyhow::Result<Self> {
        let oplog = user.get_oplog(agent_id, OplogIndex::INITIAL).await?;
        let invocations = oplog
            .invocation_starts()
            .into_iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::AgentInvocationStarted(start) => Some(&start.invocation),
                _ => None,
            })
            .collect::<Vec<_>>();
        Ok(Self {
            constructors: invocations
                .iter()
                .filter(|invocation| {
                    matches!(invocation, PublicAgentInvocation::AgentInitialization(_))
                })
                .count(),
            methods: invocations
                .iter()
                .filter_map(|invocation| match invocation {
                    PublicAgentInvocation::AgentMethodInvocation(method) => {
                        Some(method.method_name.clone())
                    }
                    _ => None,
                })
                .collect(),
        })
    }
}

#[test]
#[timeout("4m")]
async fn keyed_create_returns_201_then_409_and_leaves_the_agent_unchanged(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let Counters {
        user,
        component,
        rest,
        ..
    } = Counters::new(deps).await?;
    let key = agent_key!("Counter", "keyed-create");

    let created = rest.create(&key, true, "first", None).await?;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);
    let agent_id = OwnedAgentId::new(
        component.environment_id,
        &AgentId(agent_id_of(&created.body)?),
    );
    assert_eq!(
        agent_id,
        keyed_agent_id(
            &component,
            type_id(&user, &component, "Counter").await?,
            &key
        )?
    );
    user.invoke_and_await_agent(&component, &key, "increment", data_value!())
        .await?;
    let before = user.get_worker_metadata(&agent_id).await?;

    for idempotency_key in [None, Some("keyed-create-retry")] {
        let conflict = rest.create(&key, true, "second", idempotency_key).await?;
        assert_eq!(conflict.status, StatusCode::CONFLICT, "{}", conflict.body);
        assert_eq!(
            conflict.body["code"],
            json!(error_code::AGENT_ALREADY_EXISTS)
        );
    }

    let after = user.get_worker_metadata(&agent_id).await?;
    assert_eq!(after.fingerprint, before.fingerprint);
    assert_eq!(after.created_at, before.created_at);
    assert_eq!(after.env.get("OWNER").map(String::as_str), Some("first"));
    assert_eq!(
        StartedInvocations::of(&user, &agent_id).await?.constructors,
        1
    );
    let count = user
        .invoke_and_await_agent(&component, &key, "count", data_value!())
        .await?;
    assert_eq!(count.into_return_value(), Some(SchemaValue::U32(1)));
    Ok(())
}

#[test]
#[timeout("4m")]
async fn create_without_a_key_twice_creates_two_agents(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let Counters {
        user,
        component,
        rest,
        agents,
        ..
    } = Counters::new(deps).await?;
    let counter_type = type_id(&user, &component, "Counter").await?;
    let key = agent_key!("Counter", "unkeyed-create");

    let mut created = Vec::new();
    for _ in 0..2 {
        let response = rest.create(&key, false, "unkeyed", None).await?;
        assert_eq!(response.status, StatusCode::CREATED, "{}", response.body);
        created.push(AgentId(agent_id_of(&response.body)?));
    }
    assert_ne!(created[0], created[1]);
    for agent_id in &created {
        assert_eq!(agent_id.type_id(), Some(counter_type));
        let metadata = user
            .get_worker_metadata(&OwnedAgentId::new(component.environment_id, agent_id))
            .await?;
        assert_eq!(metadata.canonical_key, None);
        assert_eq!(
            metadata.agent_type_name,
            Some(AgentTypeName("Counter".into()))
        );
    }

    let first = agents
        .invoke_agent(
            &component.environment_id.0,
            "Counter",
            None,
            &invocation(Some(created[0].0), None, "increment", None)?,
        )
        .await?;
    assert_eq!(returned_u32(&first)?, 1);
    let second = agents
        .invoke_agent(
            &component.environment_id.0,
            "Counter",
            None,
            &invocation(Some(created[1].0), None, "count", None)?,
        )
        .await?;
    assert_eq!(returned_u32(&second)?, 0);

    // Neither agent owns the key.
    let lookup = agents
        .lookup_agent(&component.environment_id.0, "Counter", &key_request(&key)?)
        .await;
    assert_eq!(status(&lookup), 404, "{lookup:?}");
    Ok(())
}

#[test]
#[timeout("4m")]
async fn create_retried_with_the_same_idempotency_key_returns_the_first_agent(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let Counters {
        user,
        component,
        rest,
        ..
    } = Counters::new(deps).await?;
    let key = agent_key!("Counter", "idempotent-create");
    let idempotency_key = Uuid::new_v4().to_string();

    let mut created = Vec::new();
    for _ in 0..2 {
        let response = rest
            .create(&key, false, "retried", Some(&idempotency_key))
            .await?;
        assert_eq!(response.status, StatusCode::CREATED, "{}", response.body);
        created.push(response.body);
    }
    assert_eq!(created[0], created[1]);
    let agent_id = OwnedAgentId::new(
        component.environment_id,
        &AgentId(agent_id_of(&created[0])?),
    );
    assert_eq!(
        StartedInvocations::of(&user, &agent_id).await?.constructors,
        1
    );

    let fresh = rest
        .create(&key, false, "retried", Some(&Uuid::new_v4().to_string()))
        .await?;
    assert_eq!(fresh.status, StatusCode::CREATED, "{}", fresh.body);
    assert_ne!(AgentId(agent_id_of(&fresh.body)?), agent_id.agent_id);

    let changed = rest
        .create(
            &agent_key!("Counter", "idempotent-create-changed"),
            false,
            "retried",
            Some(&idempotency_key),
        )
        .await?;
    assert_eq!(
        changed.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        changed.body
    );
    assert_eq!(
        StartedInvocations::of(&user, &agent_id).await?.constructors,
        1
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn the_idempotency_key_is_read_only_from_the_header(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let Counters {
        user,
        component,
        rest,
        ..
    } = Counters::new(deps).await?;
    let key = agent_key!("Counter", "header-only");
    let idempotency_key = Uuid::new_v4().to_string();

    let mut created = HashSet::new();
    for _ in 0..2 {
        let response = rest
            .send(
                Method::POST,
                "/agent-types/Counter/agents",
                Some(json!({
                    "parameters": serde_json::to_value(parameters(&key)?)?,
                    "idempotencyKey": idempotency_key,
                })),
                None,
            )
            .await?;
        assert_eq!(response.status, StatusCode::CREATED, "{}", response.body);
        created.insert(agent_id_of(&response.body)?);
    }
    assert_eq!(created.len(), 2, "a body field must not join two creates");

    let mut request = serde_json::to_value(invocation(None, Some(&key), "increment", None)?)?;
    request["idempotencyKey"] = json!(idempotency_key);
    let mut results = Vec::new();
    for _ in 0..2 {
        let response = rest
            .send(
                Method::POST,
                "/agent-types/Counter/invoke",
                Some(request.clone()),
                None,
            )
            .await?;
        assert_eq!(response.status, StatusCode::OK, "{}", response.body);
        results.push(response.body);
    }
    assert_ne!(results[0]["idempotencyKey"], results[1]["idempotencyKey"]);

    let request = serde_json::to_value(invocation(None, Some(&key), "increment", None)?)?;
    let mut keyed = Vec::new();
    for _ in 0..2 {
        let response = rest
            .send(
                Method::POST,
                "/agent-types/Counter/invoke",
                Some(request.clone()),
                Some(&idempotency_key),
            )
            .await?;
        assert_eq!(response.status, StatusCode::OK, "{}", response.body);
        keyed.push(response.body);
    }
    assert_eq!(keyed[0], keyed[1]);

    let count = user
        .invoke_and_await_agent(&component, &key, "count", data_value!())
        .await?;
    assert_eq!(count.into_return_value(), Some(SchemaValue::U32(3)));
    Ok(())
}

/// Internal ephemeral calls use the IDs allocated by their caller. REST allocates the
/// instance and reuses it when an authenticated caller repeats its idempotency key.
#[test]
#[timeout("4m")]
async fn ephemeral_grpc_invocations_preserve_explicit_ids_and_rest_retries_reuse_the_id(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let Counters {
        component, agents, ..
    } = Counters::new(deps).await?;
    let key = agent_key!("EphemeralCounter", "unscoped");
    let type_id = type_id(&deps.admin().await, &component, "EphemeralCounter").await?;
    let idempotency_key = Uuid::new_v4().to_string();

    let worker_service = deps.worker_service();
    let mut grpc = WorkerServiceClient::connect(format!(
        "http://{}:{}",
        worker_service.grpc_host(),
        worker_service.gprc_port()
    ))
    .await?;
    let method_parameters: golem_schema::proto::golem::schema::SchemaValue = data_value!()
        .into_parts()
        .1
        .try_into()
        .map_err(|error| anyhow!("{error:?}"))?;
    let mut unscoped = Vec::new();
    for _ in 0..2 {
        let expected_agent_id = AgentId::random(type_id);
        let response = grpc
            .invoke_agent(InvokeAgentRequest {
                target: Some(id_target(&OwnedAgentId::new(
                    component.environment_id,
                    &expected_agent_id,
                ))),
                constructor: Some(proto_agent_key(&key)?),
                method_name: Some("get_id".into()),
                method_parameters: Some(method_parameters.clone()),
                mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
                idempotency_key: Some(IdempotencyKey::new(idempotency_key.clone()).into()),
                auth_ctx: Some(AuthCtx::System.into()),
                caller: Some(golem_common::model::caller::Caller::anonymous().into()),
                environment_id: Some(component.environment_id.into()),
                component_id: Some(component.id.into()),
                ..Default::default()
            })
            .await?
            .into_inner();
        let success = match response.result {
            Some(invoke_agent_response::Result::Success(success)) => success,
            other => anyhow::bail!("the unscoped invocation failed: {other:?}"),
        };
        let agent_id = success
            .agent_id
            .ok_or_else(|| anyhow!("the invocation reported no agent ID"))?;
        let agent_id = AgentId::try_from(agent_id).map_err(|error| anyhow!("{error:?}"))?;
        assert_eq!(agent_id, expected_agent_id);
        unscoped.push(agent_id);
    }
    assert_ne!(unscoped[0], unscoped[1]);

    let mut scoped = Vec::new();
    for _ in 0..2 {
        let result = agents
            .invoke_agent(
                &component.environment_id.0,
                "EphemeralCounter",
                Some(&idempotency_key),
                &invocation(None, Some(&key), "get_id", None)?,
            )
            .await?;
        scoped.push(result.agent_id);
    }
    assert_eq!(scoped[0], scoped[1]);
    assert!(!unscoped.iter().any(|agent_id| agent_id.0 == scoped[0]));
    Ok(())
}

#[test]
#[timeout("4m")]
async fn upsert_lookup_and_keyed_invoke_reach_the_keyed_agent(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let counters = Counters::new(deps).await?;
    let Counters {
        user,
        component,
        agents,
        ..
    } = &counters;
    let environment = counters.environment();
    let counter_type = type_id(user, component, "Counter").await?;
    let key = agent_key!("Counter", "upserted");
    let request = key_request(&key)?;

    for _ in 0..2 {
        let missing = agents.lookup_agent(&environment, "Counter", &request).await;
        assert_eq!(status(&missing), 404, "{missing:?}");
    }
    let expected = keyed_agent_id(component, counter_type, &key)?;
    assert!(user.get_worker_metadata_opt(&expected).await?.is_none());

    let first = agents
        .upsert_agent(&environment, "Counter", &request)
        .await?;
    let second = agents
        .upsert_agent(&environment, "Counter", &request)
        .await?;
    assert_eq!(first, second);
    assert_eq!(AgentId(first.agent_id), expected.agent_id);
    assert_eq!(expected.agent_id.type_tag(), counter_type.get());
    assert_eq!(
        agents
            .lookup_agent(&environment, "Counter", &request)
            .await?,
        first
    );

    let invoked_key = agent_key!("Counter", "invoked-by-key");
    let invoked = agents
        .invoke_agent(
            &environment,
            "Counter",
            None,
            &invocation(None, Some(&invoked_key), "increment", None)?,
        )
        .await?;
    assert_eq!(returned_u32(&invoked)?, 1);
    let invoked_id = keyed_agent_id(component, counter_type, &invoked_key)?;
    assert_eq!(AgentId(invoked.agent_id), invoked_id.agent_id);
    let looked_up = agents
        .lookup_agent(&environment, "Counter", &key_request(&invoked_key)?)
        .await?;
    assert_eq!(AgentId(looked_up.agent_id), invoked_id.agent_id);
    let metadata = user.get_worker_metadata(&invoked_id).await?;
    assert_eq!(looked_up.agent_fingerprint, metadata.fingerprint.0);
    assert_eq!(
        metadata.canonical_key,
        Some(r#"Counter("invoked-by-key")"#.to_string())
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn a_stale_expected_fingerprint_after_recreation_is_not_found_and_runs_nothing(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let counters = Counters::new(deps).await?;
    let Counters {
        user,
        component,
        agents,
        workers,
        ..
    } = &counters;
    let environment = counters.environment();
    let key = agent_key!("Counter", "recreated");
    let request = key_request(&key)?;

    let first = agents
        .upsert_agent(&environment, "Counter", &request)
        .await?;
    agents
        .invoke_agent(
            &environment,
            "Counter",
            None,
            &invocation(None, Some(&key), "increment", Some(first.agent_fingerprint))?,
        )
        .await?;
    workers
        .delete_worker(
            &environment,
            &first.agent_id,
            Some(&first.agent_fingerprint),
        )
        .await?;
    let second = agents
        .upsert_agent(&environment, "Counter", &request)
        .await?;
    assert_eq!(second.agent_id, first.agent_id);
    assert_ne!(second.agent_fingerprint, first.agent_fingerprint);

    for (agent_id, key) in [(None, Some(&key)), (Some(first.agent_id), None)] {
        let stale = agents
            .invoke_agent(
                &environment,
                "Counter",
                None,
                &invocation(agent_id, key, "increment", Some(first.agent_fingerprint))?,
            )
            .await;
        assert_eq!(status(&stale), 404, "{stale:?}");
    }
    let stale = workers
        .get_worker_metadata(
            &environment,
            &first.agent_id,
            Some(&first.agent_fingerprint),
        )
        .await;
    assert_eq!(status(&stale), 404, "{stale:?}");

    let agent_id = OwnedAgentId::new(component.environment_id, &AgentId(second.agent_id));
    assert_eq!(
        StartedInvocations::of(user, &agent_id).await?.methods,
        Vec::<String>::new()
    );
    let current = agents
        .invoke_agent(
            &environment,
            "Counter",
            None,
            &invocation(
                Some(second.agent_id),
                None,
                "count",
                Some(second.agent_fingerprint),
            )?,
        )
        .await?;
    assert_eq!(returned_u32(&current)?, 0);
    Ok(())
}

#[test]
#[timeout("4m")]
async fn per_type_list_and_find_return_only_the_agents_of_the_type(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let counters = Counters::new(deps).await?;
    let Counters {
        component, agents, ..
    } = &counters;
    let environment = counters.environment();

    let mut expected: Vec<(&str, HashSet<Uuid>)> = Vec::new();
    for (agent_type, count) in [("Counter", 3), ("ScheduleCounter", 2)] {
        let mut ids = HashSet::new();
        for index in 0..count {
            let key = agent_key!(agent_type, format!("listed-{index}"));
            let reference = agents
                .upsert_agent(&environment, agent_type, &key_request(&key)?)
                .await?;
            ids.insert(reference.agent_id);
        }
        expected.push((agent_type, ids));
    }

    for (agent_type, ids) in &expected {
        for component_name in [
            None,
            Some(component.component_name.0.as_str()),
            Some("another-component"),
        ] {
            let listed = agents
                .get_agents_metadata(
                    &environment,
                    agent_type,
                    component_name,
                    None,
                    None,
                    Some(100),
                    None,
                )
                .await?;
            let found = agents
                .find_agents_metadata(
                    &environment,
                    agent_type,
                    component_name,
                    &WorkersMetadataRequest {
                        filter: None,
                        cursor: None,
                        count: Some(100),
                        precise: None,
                        page_scan: None,
                    },
                )
                .await?;
            for response in [listed, found] {
                assert!(response.cursor.is_none());
                assert!(
                    response.workers.iter().all(|worker| worker.agent_type_name
                        == Some(AgentTypeName(agent_type.to_string()))),
                    "{agent_type}: {:?}",
                    response.workers
                );
                assert_eq!(
                    &response
                        .workers
                        .iter()
                        .map(|worker| worker.agent_id.0)
                        .collect::<HashSet<_>>(),
                    &if component_name == Some("another-component") {
                        HashSet::new()
                    } else {
                        ids.clone()
                    }
                );
            }
        }
    }
    Ok(())
}

#[test]
#[timeout("4m")]
async fn agent_responses_have_no_component_id(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let Counters {
        user,
        component,
        rest,
        ..
    } = Counters::new(deps).await?;
    let key = agent_key!("Counter", "no-component-id");
    let key_body = json!({ "parameters": serde_json::to_value(parameters(&key)?)? });

    let created = rest.create(&key, true, "shape", None).await?;
    assert_eq!(created.status, StatusCode::CREATED);
    let agent_id = agent_id_of(&created.body)?;
    let conflict = rest.create(&key, true, "shape", None).await?;
    assert_eq!(conflict.status, StatusCode::CONFLICT);
    for path in [
        "/agent-types/Counter/agents/upsert",
        "/agent-types/Counter/agents/lookup",
    ] {
        let response = rest
            .send(Method::POST, path, Some(key_body.clone()), None)
            .await?;
        assert_eq!(response.status, StatusCode::OK, "{path}: {}", response.body);
    }
    let invoked = rest
        .send(
            Method::POST,
            "/agent-types/Counter/invoke",
            Some(serde_json::to_value(invocation(
                None,
                Some(&key),
                "increment",
                None,
            )?)?),
            None,
        )
        .await?;
    assert_eq!(invoked.status, StatusCode::OK);
    for (method, path, body) in [
        (Method::GET, "/agent-types/Counter/agents".to_string(), None),
        (
            Method::POST,
            "/agent-types/Counter/agents/find".to_string(),
            Some(json!({})),
        ),
        (Method::GET, format!("/agents/{agent_id}"), None),
        (
            Method::GET,
            format!("/agents/{agent_id}/oplog?from=0&count=100"),
            None,
        ),
    ] {
        let response = rest.send(method, &path, body, None).await?;
        assert_eq!(response.status, StatusCode::OK, "{path}: {}", response.body);
    }
    let unknown = AgentId::random(type_id(&user, &component, "Counter").await?);
    let missing = rest
        .send(Method::GET, &format!("/agents/{}", unknown.0), None, None)
        .await?;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    Ok(())
}

/// The deployment revision of an environment and the registry type ID of `SnapshotCounter` in it.
struct DeployedType {
    revision: u64,
    type_id: TypeId,
}

impl DeployedType {
    async fn current(
        counters: &Counters,
        registry: &impl RegistryServiceClient,
    ) -> anyhow::Result<Self> {
        let revision = counters
            .user
            .get_last_deployment_revision(&counters.component.environment_id)?
            .get();
        let type_id = registry
            .get_deployment_agent_type(&counters.environment(), revision, "SnapshotCounter")
            .await?
            .type_id;
        Ok(Self { revision, type_id })
    }
}

/// A `SnapshotCounter` key and the agent ID it maps to.
struct KeyedId {
    key: ParsedAgentKey,
    agent_id: AgentId,
}

/// `SnapshotCounter` keys whose agent IDs, under `type_id`, `routing_table` assigns to
/// `executor`. Each candidate key is returned at most once.
struct ProbeKeys<'a> {
    component: &'a ComponentDto,
    type_id: TypeId,
    routing_table: RoutingTable,
    executor: Pod,
    candidates: Range<u32>,
}

impl ProbeKeys<'_> {
    fn next_key(&mut self) -> anyhow::Result<KeyedId> {
        for candidate in self.candidates.by_ref() {
            let key = agent_key!("SnapshotCounter", format!("after-redeploy-{candidate}"));
            let agent_id = keyed_agent_id(self.component, self.type_id, &key)?.agent_id;
            let owner = self
                .routing_table
                .lookup(&agent_id)
                .ok_or_else(|| anyhow!("No executor owns candidate agent {agent_id}"))?;
            if *owner == self.executor {
                return Ok(KeyedId { key, agent_id });
            }
        }
        Err(anyhow!(
            "Exhausted candidate keys for executor {}",
            self.executor
        ))
    }
}

/// Upserts the `SnapshotCounter` agent of `key` and increments it once.
async fn create_agent_before_redeploy(
    counters: &Counters,
    key: &ParsedAgentKey,
    first_type: TypeId,
) -> anyhow::Result<AgentReference> {
    let environment = counters.environment();
    let before = counters
        .agents
        .upsert_agent(&environment, "SnapshotCounter", &key_request(key)?)
        .await?;
    assert_eq!(AgentId(before.agent_id).type_tag(), first_type.get());
    counters
        .agents
        .invoke_agent(
            &environment,
            "SnapshotCounter",
            None,
            &invocation(None, Some(key), "increment", None)?,
        )
        .await?;
    Ok(before)
}

/// Updates the component to `it_agent_counters_v2_release`, and checks that the new deployment
/// keeps the type ID of `SnapshotCounter`.
async fn redeploy_with_the_same_type(
    counters: &Counters,
    registry: &impl RegistryServiceClient,
    first: &DeployedType,
) -> anyhow::Result<DeployedType> {
    counters
        .user
        .update_component(&counters.component.id, "it_agent_counters_v2_release")
        .await?;
    let second = DeployedType::current(counters, registry).await?;
    assert!(second.revision > first.revision);
    assert_eq!(second.type_id, first.type_id);
    Ok(second)
}

/// Probes new agents on the executor of `probe_keys` until one reports component version 2, and
/// checks that `pinned` stayed on that executor. A new probe key cannot reuse an agent created on
/// the previous revision. Matching the warmed executor matters because current component metadata
/// is cached per executor.
async fn wait_for_version_2_on_the_executor(
    deps: &EnvBasedTestDependencies,
    counters: &Counters,
    probe_keys: &mut ProbeKeys<'_>,
    pinned: [AgentId; 2],
) -> anyhow::Result<()> {
    let environment = counters.environment();
    let executor = probe_keys.executor;
    let probe_keys = RefCell::new(probe_keys);
    let attempts = Cell::new(0);
    let last_probe = Cell::new(None);
    let last_version = RefCell::new(None);
    let readiness = within(
        READINESS_TIMEOUT,
        "deployment readiness",
        poll_until(
            READINESS_TIMEOUT,
            READINESS_POLL,
            "deployment readiness",
            || async {
                let KeyedId {
                    key: probe_key,
                    agent_id: probe_id,
                } = probe_keys.borrow_mut().next_key()?;
                attempts.set(attempts.get() + 1);
                last_probe.set(Some(probe_id));
                let probe = counters
                    .agents
                    .upsert_agent(&environment, "SnapshotCounter", &key_request(&probe_key)?)
                    .await?;
                let result = counters
                    .agents
                    .invoke_agent(
                        &environment,
                        "SnapshotCounter",
                        None,
                        &invocation(Some(probe.agent_id), None, "component_version", None)?,
                    )
                    .await;
                let cleanup = counters
                    .workers
                    .delete_worker(
                        &environment,
                        &probe.agent_id,
                        Some(&probe.agent_fingerprint),
                    )
                    .await;
                let result = match (result, cleanup) {
                    (Ok(result), Ok(_)) => result,
                    (Err(invocation), Err(cleanup)) => anyhow::bail!(
                        "Probe invocation failed: {invocation}; probe cleanup failed: {cleanup}"
                    ),
                    (Err(error), _) => return Err(error.into()),
                    (_, Err(error)) => return Err(error.into()),
                };
                assert_eq!(probe.agent_id, probe_id.0);
                let version = returned(&result);
                *last_version.borrow_mut() = version.clone();
                tracing::debug!(
                    %executor,
                    %probe_id,
                    attempts = attempts.get(),
                    version = ?version,
                    "Observed deployment readiness probe"
                );
                match version {
                    Some(SchemaValue::U32(2)) => {
                        let current_routing = deps.shard_manager().get_routing_table().await?;
                        for id in pinned.into_iter().chain([probe_id]) {
                            anyhow::ensure!(
                                current_routing.lookup(&id) == Some(&executor),
                                "Agent {id} moved away from executor {executor} during readiness"
                            );
                        }
                        Ok(Ok(()))
                    }
                    Some(SchemaValue::U32(1)) => {
                        Ok(Err(format!("probe {probe_id} reported version 1")))
                    }
                    unexpected => anyhow::bail!("Unexpected probe version: {unexpected:?}"),
                }
            },
        ),
    )
    .await
    .and_then(|readiness| readiness);
    readiness.with_context(|| {
        format!(
            "Waiting for SnapshotCounter version 2 on executor {executor}: \
             attempts={}, last_probe={:?}, last_version={:?}",
            attempts.get(),
            last_probe.get(),
            last_version.borrow()
        )
    })
}

/// A new agent gets the type tag of the new deployment and runs version 2; the agent created
/// before the redeploy keeps its ID, its state and version 1.
async fn check_new_and_retained_agents(
    counters: &Counters,
    after_key: &ParsedAgentKey,
    second_type: TypeId,
    before_key: &ParsedAgentKey,
    before: &AgentReference,
) -> anyhow::Result<()> {
    let environment = counters.environment();
    let agents = &counters.agents;
    let after = agents
        .upsert_agent(&environment, "SnapshotCounter", &key_request(after_key)?)
        .await?;
    assert_eq!(AgentId(after.agent_id).type_tag(), second_type.get());
    let version = agents
        .invoke_agent(
            &environment,
            "SnapshotCounter",
            None,
            &invocation(Some(after.agent_id), None, "component_version", None)?,
        )
        .await?;
    assert_eq!(returned_u32(&version)?, 2);

    let again = agents
        .upsert_agent(&environment, "SnapshotCounter", &key_request(before_key)?)
        .await?;
    assert_eq!(&again, before);
    let count = agents
        .invoke_agent(
            &environment,
            "SnapshotCounter",
            None,
            &invocation(Some(before.agent_id), None, "get", None)?,
        )
        .await?;
    assert_eq!(returned_u32(&count)?, 1);
    let retained_version = agents
        .invoke_agent(
            &environment,
            "SnapshotCounter",
            None,
            &invocation(Some(before.agent_id), None, "component_version", None)?,
        )
        .await?;
    assert_eq!(returned_u32(&retained_version)?, 1);
    Ok(())
}

#[test]
#[timeout("6m")]
async fn the_type_tag_of_agent_ids_is_the_registry_type_id_across_redeploys(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let counters = Counters::new(deps).await?;
    let registry = counters.user.registry_service_client().await;

    let first = DeployedType::current(&counters, &registry).await?;
    assert_eq!(
        type_id(&counters.user, &counters.component, "SnapshotCounter").await?,
        first.type_id
    );

    let before_key = agent_key!("SnapshotCounter", "before-redeploy");
    let before = create_agent_before_redeploy(&counters, &before_key, first.type_id).await?;

    let routing_table = deps.shard_manager().get_routing_table().await?;
    let before_id = AgentId(before.agent_id);
    let executor = *routing_table
        .lookup(&before_id)
        .ok_or_else(|| anyhow!("No executor owns the pre-deployment agent {before_id}"))?;
    let mut probe_keys = ProbeKeys {
        component: &counters.component,
        type_id: first.type_id,
        routing_table,
        executor,
        candidates: PROBE_CANDIDATES,
    };
    let after = probe_keys.next_key()?;

    let second = redeploy_with_the_same_type(&counters, &registry, &first).await?;
    wait_for_version_2_on_the_executor(
        deps,
        &counters,
        &mut probe_keys,
        [before_id, after.agent_id],
    )
    .await?;

    tracing::debug!(after_id = %after.agent_id, "Creating agent after deployment readiness");
    check_new_and_retained_agents(&counters, &after.key, second.type_id, &before_key, &before).await
}

/// The status of every management endpoint of one agent.
async fn management_statuses(
    client: &WorkerClientLive,
    environment: Uuid,
    agent: Uuid,
    revision: u64,
) -> Vec<(&'static str, u16)> {
    vec![
        (
            "get_worker_metadata",
            status(&client.get_worker_metadata(&environment, &agent, None).await),
        ),
        (
            "complete_promise",
            status(
                &client
                    .complete_promise(
                        &environment,
                        &agent,
                        &CompleteParameters {
                            oplog_idx: 1,
                            fingerprint: Uuid::new_v4(),
                            data: vec![],
                        },
                    )
                    .await,
            ),
        ),
        (
            "simulate_crash",
            status(&client.simulate_crash(&environment, &agent, None).await),
        ),
        (
            "resume_worker",
            status(&client.resume_worker(&environment, &agent, None).await),
        ),
        (
            "update_worker",
            status(
                &client
                    .update_worker(
                        &environment,
                        &agent,
                        None,
                        &UpdateWorkerRequest {
                            mode: AgentUpdateMode::Automatic,
                            target_revision: revision,
                            disable_wakeup: None,
                            drain_timeout_nanos: None,
                            cancel_in_flight: None,
                        },
                    )
                    .await,
            ),
        ),
        (
            "get_oplog",
            status(
                &client
                    .get_oplog(
                        &environment,
                        &agent,
                        Some(0),
                        10,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    )
                    .await,
            ),
        ),
        (
            "get_oplog_entry",
            status(
                &client
                    .get_oplog_entry(&environment, &agent, 1, None, None, None, None, None, None)
                    .await,
            ),
        ),
        (
            "get_files",
            status(
                &client
                    .get_files(&environment, &agent, "/", None, None)
                    .await,
            ),
        ),
        (
            "get_agent_wallet",
            status(&client.get_agent_wallet(&environment, &agent, None).await),
        ),
        (
            "get_file_content",
            status(
                &client
                    .get_file_content(&environment, &agent, "/missing.txt", None, None)
                    .await,
            ),
        ),
        (
            "activate_plugin",
            status(&client.activate_plugin(&environment, &agent, 0, None).await),
        ),
        (
            "deactivate_plugin",
            status(
                &client
                    .deactivate_plugin(&environment, &agent, 0, None)
                    .await,
            ),
        ),
        (
            "revert_worker",
            status(
                &client
                    .revert_worker(
                        &environment,
                        &agent,
                        None,
                        &RevertWorkerTarget::RevertLastInvocations(RevertLastInvocations {
                            number_of_invocations: 1,
                        }),
                    )
                    .await,
            ),
        ),
        (
            "fork_worker",
            status(
                &client
                    .fork_worker(
                        &environment,
                        &agent,
                        None,
                        &ForkWorkerRequest {
                            oplog_index_cutoff: 1,
                        },
                    )
                    .await,
            ),
        ),
        (
            "delete_worker",
            status(&client.delete_worker(&environment, &agent, None).await),
        ),
    ]
}

fn assert_all(statuses: Vec<(&'static str, u16)>, expected: u16, context: &str) {
    let unexpected = statuses
        .into_iter()
        .filter(|(_, status)| *status != expected)
        .collect::<Vec<_>>();
    assert!(
        unexpected.is_empty(),
        "{context}: expected {expected} from every endpoint, got {unexpected:?}"
    );
}

#[test]
#[timeout("4m")]
async fn management_endpoints_deny_strangers_and_report_unknown_agents_to_the_owner(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let Counters {
        user: owner,
        component,
        workers: owners,
        ..
    } = Counters::new(deps).await?;
    let stranger = deps.user().await?;
    let environment = component.environment_id.0;
    let revision = component.revision.get();
    let counter_type = type_id(&owner, &component, "Counter").await?;

    let key = agent_key!("Counter", "guarded");
    let existing = owner.start_agent(&component.id, key.clone()).await?;
    let unknown = AgentId::random(counter_type);

    // A denial on an agent named by its ID is the answer of an unknown ID (5.3 Rule 21).
    let strangers = worker_client(&stranger).await;
    assert_all(
        management_statuses(&strangers, environment, existing.agent_id.0, revision).await,
        404,
        "a stranger on an existing agent",
    );
    assert_all(
        management_statuses(&strangers, environment, unknown.0, revision).await,
        404,
        "a stranger on an unknown agent",
    );
    assert!(owner.get_worker_metadata_opt(&existing).await?.is_some());

    // The per-type endpoints do not show a stranger the agent type, so the existing and the
    // unknown agent give the same answer, and nothing is created.
    let stranger_agents = agent_client(&stranger).await;
    for agent_id in [existing.agent_id.0, unknown.0] {
        let invoked = stranger_agents
            .invoke_agent(
                &environment,
                "Counter",
                None,
                &invocation(Some(agent_id), None, "increment", None)?,
            )
            .await;
        assert_eq!(status(&invoked), 404, "{invoked:?}");
    }
    let unknown_key = agent_key!("Counter", "stranger-upsert");
    let upserted = stranger_agents
        .upsert_agent(&environment, "Counter", &key_request(&unknown_key)?)
        .await;
    assert_eq!(status(&upserted), 404, "{upserted:?}");
    assert!(
        owner
            .get_worker_metadata_opt(&keyed_agent_id(&component, counter_type, &unknown_key)?)
            .await?
            .is_none()
    );

    assert_all(
        management_statuses(&owners, environment, unknown.0, revision).await,
        404,
        "the owner on an unknown agent",
    );
    assert!(
        owner
            .get_worker_metadata_opt(&OwnedAgentId::new(component.environment_id, &unknown))
            .await?
            .is_none()
    );
    let count = owner
        .invoke_and_await_agent(&component, &key, "count", data_value!())
        .await?;
    assert_eq!(count.into_return_value(), Some(SchemaValue::U32(0)));
    Ok(())
}
