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

//! A denial for an agent, an invocation or a promise that a request names by its ID is
//! byte-identical to an unknown ID of its kind (5.3 Rule 21).

use golem_client::api::InvocationClient;
use golem_client::model::CompleteParameters;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::api::error_code;
use golem_common::model::oplog::OplogIndex;
use golem_common::model::{AgentId, IdempotencyKey, PromiseId};
use golem_common::{agent_key, data_value};
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use integration_tests::agents::agent_type_id;
use integration_tests::registry::{env_path, share_permissions};
use pretty_assertions::assert_eq;
use reqwest::StatusCode;
use test_r::{inherit_test_dep, test, timeout};
use uuid::Uuid;

inherit_test_dep!(EnvBasedTestDependencies);

type User = TestUserContext<EnvBasedTestDependencies>;

/// What a caller receives: the status, every header except `date`, and the body.
#[derive(Debug, PartialEq)]
struct Received {
    status: StatusCode,
    headers: Vec<(String, Vec<u8>)>,
    body: String,
}

async fn get_agent(user: &User, environment: Uuid, agent_id: &AgentId) -> anyhow::Result<Received> {
    let worker_service = user.deps.worker_service();
    let url = format!(
        "http://{}:{}/v1/runtime/envs/{environment}/agents/{agent_id}",
        worker_service.http_host(),
        worker_service.http_port(),
    );
    let response = reqwest::Client::new()
        .get(url)
        .bearer_auth(user.token.secret())
        .send()
        .await?;
    received(response).await
}

/// Sends `method` to the worker service's path `segments`, each percent-encoded, with `body` as
/// JSON when there is one.
async fn send(
    user: &User,
    method: reqwest::Method,
    segments: &[&str],
    body: Option<serde_json::Value>,
) -> anyhow::Result<Received> {
    let worker_service = user.deps.worker_service();
    let mut url = reqwest::Url::parse(&format!(
        "http://{}:{}",
        worker_service.http_host(),
        worker_service.http_port(),
    ))?;
    url.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("the worker service URL has no path"))?
        .extend(segments);
    let mut request = reqwest::Client::new()
        .request(method, url)
        .bearer_auth(user.token.secret());
    if let Some(body) = body {
        request = request.json(&body);
    }
    received(request.send().await?).await
}

/// A read of the invocation `id`, or its cancel.
async fn invocation(
    user: &User,
    environment: &str,
    id: &str,
    cancel: bool,
) -> anyhow::Result<Received> {
    let mut path = vec!["v1", "runtime", "envs", environment, "invocations", id];
    if cancel {
        path.push("cancel");
        send(user, reqwest::Method::POST, &path, None).await
    } else {
        send(user, reqwest::Method::GET, &path, None).await
    }
}

/// A completion of `promise` with no data.
async fn complete(user: &User, environment: &str, promise: &PromiseId) -> anyhow::Result<Received> {
    let agent_id = promise.agent_id.to_string();
    let body = serde_json::to_value(CompleteParameters {
        oplog_idx: promise.oplog_idx.as_u64(),
        fingerprint: promise.fingerprint.0,
        data: Vec::new(),
    })?;
    let path = [
        "v1",
        "runtime",
        "envs",
        environment,
        "agents",
        &agent_id,
        "complete",
    ];
    send(user, reqwest::Method::POST, &path, Some(body)).await
}

/// A read of the oplog of an agent.
#[derive(Clone, Copy, Debug)]
enum OplogRead {
    Page,
    /// The entry at index 1.
    Entry,
    Search,
}

async fn read_oplog(
    user: &User,
    environment: Uuid,
    agent_id: &AgentId,
    read: OplogRead,
) -> anyhow::Result<Received> {
    let worker_service = user.deps.worker_service();
    let oplog = format!(
        "http://{}:{}/v1/runtime/envs/{environment}/agents/{agent_id}/oplog",
        worker_service.http_host(),
        worker_service.http_port(),
    );
    let client = reqwest::Client::new();
    let request = match read {
        OplogRead::Page => client.get(oplog).query(&[("count", "10")]),
        OplogRead::Entry => client.get(format!("{oplog}/1")),
        OplogRead::Search => client
            .get(oplog)
            .query(&[("count", "10"), ("query", "increment")]),
    };
    received(request.bearer_auth(user.token.secret()).send().await?).await
}

async fn received(response: reqwest::Response) -> anyhow::Result<Received> {
    let status = response.status();
    let mut headers = response
        .headers()
        .iter()
        .filter(|(name, _)| *name != reqwest::header::DATE)
        .map(|(name, value)| (name.to_string(), value.as_bytes().to_vec()))
        .collect::<Vec<_>>();
    headers.sort();
    let body = response.text().await?;
    Ok(Received {
        status,
        headers,
        body,
    })
}

#[test]
#[timeout("4m")]
async fn a_denied_agent_id_gets_the_answer_of_an_unknown_agent_id(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let owner = deps.user().await?;
    let (_, env) = owner.app_and_env().await?;
    let component = owner
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;
    let stranger = deps.user().await?;
    let environment = component.environment_id.0;
    let counter_type = agent_type_id(&owner, &component, &AgentTypeName("Counter".into())).await?;
    let existing = owner
        .start_agent(&component.id, agent_key!("Counter", "guarded"))
        .await?
        .agent_id;
    let unknown = AgentId::random(counter_type);

    let unknown_to_owner = get_agent(&owner, environment, &unknown).await?;
    let unknown_to_stranger = get_agent(&stranger, environment, &unknown).await?;
    let denied = get_agent(&stranger, environment, &existing).await?;

    // An unknown agent ID is not found, with the same answer to the owner and to a stranger.
    assert_eq!(unknown_to_owner.status, StatusCode::NOT_FOUND);
    assert_eq!(unknown_to_stranger, unknown_to_owner);

    // The denied answer differs from the unknown one only in the ID that the request named.
    let denied_with_the_unknown_id = Received {
        body: denied
            .body
            .replace(&existing.to_string(), &unknown.to_string()),
        ..denied
    };
    assert_eq!(denied_with_the_unknown_id, unknown_to_owner);
    Ok(())
}

/// A caller that may view an agent but not read its oplog cannot tell a missing agent from one
/// whose oplog it may not read: a page read, an entry read and a search of either agent get the
/// owner's answer for a missing agent.
#[test]
#[timeout("4m")]
async fn an_oplog_read_without_oplog_read_gets_the_answer_of_an_unknown_agent_id(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let owner = deps.user().await?;
    let (_, env) = owner.app_and_env().await?;
    let component = owner
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;
    let environment = component.environment_id.0;
    let counter_type = agent_type_id(&owner, &component, &AgentTypeName("Counter".into())).await?;
    let key = agent_key!("Counter", "oplog-guarded");
    let existing = owner
        .start_agent(&component.id, key.clone())
        .await?
        .agent_id;
    owner
        .invoke_and_await_agent(&component, &key, "increment", data_value!())
        .await?;
    let unknown = AgentId::random(counter_type);

    let viewer = deps.user().await?;
    let prefix = env_path(&owner, &env);
    let email = viewer.account_email.as_str();
    share_permissions(
        &owner,
        &viewer,
        "agent-view-without-oplog-read",
        vec![
            format!("environment({prefix}) @ {email} : view :"),
            format!("component({prefix}/*) @ {email} : view : *"),
            format!("agent({prefix}/*/*) @ {email} : view : *"),
        ],
    )
    .await?;
    assert_eq!(
        get_agent(&viewer, environment, &existing).await?.status,
        StatusCode::OK,
        "the viewer may view the existing agent"
    );

    for read in [OplogRead::Page, OplogRead::Entry, OplogRead::Search] {
        assert_eq!(
            read_oplog(&owner, environment, &existing, read)
                .await?
                .status,
            StatusCode::OK,
            "the owner reads the oplog of the existing agent: {read:?}"
        );
        let unknown_to_owner = read_oplog(&owner, environment, &unknown, read).await?;
        let unknown_to_viewer = read_oplog(&viewer, environment, &unknown, read).await?;
        let denied = read_oplog(&viewer, environment, &existing, read).await?;

        // The owner's read of a missing agent is not found as an agent.
        assert_eq!(unknown_to_owner.status, StatusCode::NOT_FOUND, "{read:?}");
        assert!(
            unknown_to_owner.body.contains(error_code::AGENT_NOT_FOUND),
            "{read:?}: {}",
            unknown_to_owner.body
        );

        // The viewer gets the same answer for the missing agent, and for the existing agent
        // differs from it only in the ID that the request named.
        assert_eq!(unknown_to_viewer, unknown_to_owner, "{read:?}");
        let denied_with_the_unknown_id = Received {
            body: denied
                .body
                .replace(&existing.to_string(), &unknown.to_string()),
            ..denied
        };
        assert_eq!(denied_with_the_unknown_id, unknown_to_owner, "{read:?}");
    }
    Ok(())
}

/// A read or a cancel of a denied invocation ID answers as an unknown invocation ID, not as an
/// unknown agent: the request addresses the invocation (5.3 D27).
#[test]
#[timeout("4m")]
async fn a_denied_invocation_id_gets_the_answer_of_an_unknown_invocation_id(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let owner = deps.user().await?;
    let (_, env) = owner.app_and_env().await?;
    let component = owner
        .component(&env.id, "golem_it_agent_rpc_rust_release")
        .store()
        .await?;
    let stranger = deps.user().await?;
    let environment = env.id.0.to_string();
    let agent = agent_key!("RpcBlockingCounter", "denied-invocation");
    let agent_id = owner.start_agent(&component.id, agent.clone()).await?;
    let key = IdempotencyKey::fresh();
    owner
        .invoke_and_await_agent_with_key(&component, &agent, &key, "get_value", data_value!())
        .await?;
    let existing = owner
        .deps
        .worker_service()
        .invocation_http_client(&owner.token)
        .await
        .lookup_invocations(
            &env.id.0,
            Some(&agent_id.agent_id.0),
            None,
            None,
            None,
            &key.value,
        )
        .await?
        .invocations
        .remove(0)
        .invocation_id;
    let unknown = format!("{}.{}", agent_id.agent_id, Uuid::new_v4());

    for cancel in [false, true] {
        let unknown_to_owner = invocation(&owner, &environment, &unknown, cancel).await?;
        let unknown_to_stranger = invocation(&stranger, &environment, &unknown, cancel).await?;
        let denied = invocation(&stranger, &environment, &existing, cancel).await?;

        // An unknown invocation ID is not found as an invocation, with the same answer to the
        // owner and to a stranger.
        assert_eq!(
            unknown_to_owner.status,
            StatusCode::NOT_FOUND,
            "cancel={cancel}"
        );
        assert!(
            unknown_to_owner
                .body
                .contains(error_code::INVOCATION_NOT_FOUND),
            "cancel={cancel}: {}",
            unknown_to_owner.body
        );
        assert_eq!(unknown_to_stranger, unknown_to_owner, "cancel={cancel}");

        // The denied answer differs from the unknown one only in the ID that the request named.
        let denied_with_the_unknown_id = Received {
            body: denied.body.replace(&existing, &unknown),
            ..denied
        };
        assert_eq!(
            denied_with_the_unknown_id, unknown_to_owner,
            "cancel={cancel}"
        );
    }
    Ok(())
}

/// A completion of a denied promise ID answers as an unknown promise ID, not as an unknown
/// agent: the request addresses the promise (5.3 D27).
#[test]
#[timeout("4m")]
async fn a_denied_promise_id_gets_the_answer_of_an_unknown_promise_id(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let owner = deps.user().await?;
    let (_, env) = owner.app_and_env().await?;
    let component = owner
        .component(&env.id, "golem_it_agent_rpc_rust_release")
        .store()
        .await?;
    let stranger = deps.user().await?;
    let environment = env.id.0.to_string();
    let agent = agent_key!("RpcBlockingCounter", "denied-promise");
    owner.start_agent(&component.id, agent.clone()).await?;
    let existing = owner
        .invoke_and_await_agent(&component, &agent, "create_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    // An unknown index with as many digits as the real one, so that the two answers also have the
    // same content length.
    let index = existing.oplog_idx.as_u64();
    let unknown_index = if (index + 1).to_string().len() == index.to_string().len() {
        index + 1
    } else {
        index - 1
    };
    let unknown = PromiseId {
        oplog_idx: OplogIndex::from_u64(unknown_index),
        ..existing.clone()
    };

    let unknown_to_owner = complete(&owner, &environment, &unknown).await?;
    let unknown_to_stranger = complete(&stranger, &environment, &unknown).await?;
    let denied = complete(&stranger, &environment, &existing).await?;

    // An unknown promise ID is not found as a promise, with the same answer to the owner and to
    // a stranger.
    assert_eq!(unknown_to_owner.status, StatusCode::NOT_FOUND);
    assert!(
        unknown_to_owner
            .body
            .contains(error_code::PROMISE_NOT_FOUND),
        "{}",
        unknown_to_owner.body
    );
    assert_eq!(unknown_to_stranger, unknown_to_owner);

    // The denied answer differs from the unknown one only in the ID that the request named.
    let denied_with_the_unknown_id = Received {
        body: denied
            .body
            .replace(&existing.to_string(), &unknown.to_string()),
        ..denied
    };
    assert_eq!(denied_with_the_unknown_id, unknown_to_owner);
    Ok(())
}
