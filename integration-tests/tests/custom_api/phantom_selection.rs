use super::SelectorRoute;
use super::http_test_context::HttpTestContext;
use super::stream_requests::{fork_request, header};
use axum::Router;
use axum::body::Bytes;
use axum::routing::post;
use golem_api_grpc::proto::golem::registry::v1::{
    GetActiveRoutesForDomainRequest, get_active_routes_for_domain_response,
    registry_service_client::RegistryServiceClient,
};
use golem_client::model::ComponentDto;
use golem_common::agent_key;
use golem_common::base_model::agent::AgentTypeName;
use golem_common::model::agent::OwnedAgentId;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::{AgentId, AgentStatus};
use golem_service_base::custom_api::CompiledRoutes;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, poll_until, within};
use golem_test_framework::local_http::LocalHttpServer;
use integration_tests::agents::{agent_type_id, create_agent, derive_keyed_agent_id};
use reqwest::{Method, Response, StatusCode};
use serde_json::{Value, json};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use uuid::Uuid;

/// The Durable Streams session that the fork tests read from.
const SESSION: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";

inherit_test_dep!(EnvBasedTestDependencies);

/// How long a root whose stream slot was deleted may take to fail.
const FAILED_DEADLINE: Duration = Duration::from_secs(20);
const POLL_INTERVAL: Duration = Duration::from_millis(20);

async fn context(deps: &EnvBasedTestDependencies) -> anyhow::Result<HttpTestContext> {
    HttpTestContext::builder("golem_it_agent_sdk_rust_release", "golem-it:agent-sdk-rust")
        .agents([
            "SelectedQueryAgent",
            "SelectedRequiredQueryAgent",
            "SelectedPathAgent",
            "SelectedRequiredPathAgent",
            "DurableStreamAgent",
            "PhantomStreamAgent",
            "EphemeralStreamAgent",
        ])
        .build(deps)
        .await
}

/// A selector mount with a `create` route.
struct MountedCreate {
    create: &'static str,
    agent_type: &'static str,
    route: SelectorRoute,
}

fn mounted_creates() -> [MountedCreate; 2] {
    [
        MountedCreate {
            create: "/selected-query/create",
            agent_type: "SelectedQueryAgent",
            route: SelectorRoute::query("selected-query"),
        },
        MountedCreate {
            create: "/selected-path/create",
            agent_type: "SelectedPathAgent",
            route: SelectorRoute::path("selected-path"),
        },
    ]
}

fn selected(path: &str, selector: Uuid) -> String {
    format!("{path}?instance={selector}")
}

async fn state(agent: &HttpTestContext, path: &str, expected: u32) -> anyhow::Result<()> {
    let response = agent.get(path).send().await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.json::<Value>().await?, json!(expected));
    Ok(())
}

async fn set(agent: &HttpTestContext, path: &str) -> anyhow::Result<()> {
    agent.post(path).send().await?.error_for_status()?;
    Ok(())
}

#[test]
#[timeout("240s")]
async fn mounted_create_rejects_reserved_body_fields(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let agent = context(deps).await?;
    for mount in mounted_creates() {
        for (field, value) in [
            (
                "env",
                json!({"PAYMENT_API_URL": "https://untrusted.example"}),
            ),
            ("env", json!({})),
            ("config", json!([{"path": ["admin"], "value": true}])),
            ("config", json!([])),
            ("keyed", json!(false)),
        ] {
            let mut body = json!({"id": "constructor from body"});
            body[field] = value;
            let response = agent.post(mount.create).json(&body).send().await?;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
            assert!(!response.headers().contains_key("location"));
        }
    }
    Ok(())
}

#[test]
#[timeout("240s")]
async fn mounted_create_returns_constructor_state_and_anonymous_distinct_ids(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let agent = context(deps).await?;
    for mount in mounted_creates() {
        let key = Uuid::new_v4().to_string();
        let mut ids = Vec::new();
        for _ in 0..2 {
            let response = agent
                .post(mount.create)
                .header("idempotency-key", &key)
                .json(&json!({"id": "constructor from body"}))
                .send()
                .await?;
            assert_eq!(response.status(), StatusCode::CREATED);
            let location = header(response.headers(), "location");
            let body = response.json::<Value>().await?;
            assert_eq!(body.as_object().unwrap().len(), 2);
            let id = body["agentId"].as_str().unwrap().parse::<Uuid>()?;
            assert!(body["agentFingerprint"].as_str().is_some());
            assert_eq!(location, mount.route.root(id));
            let state = agent.get(&location).send().await?;
            assert_eq!(state.status(), StatusCode::OK);
            assert_eq!(state.json::<Value>().await?, json!("constructor from body"));
            let metadata = agent
                .user
                .get_worker_metadata(&OwnedAgentId::new(agent.env_id, &AgentId(id)))
                .await?;
            assert_eq!(metadata.canonical_key, None);
            ids.push(id);
        }
        assert_ne!(ids[0], ids[1]);
    }
    Ok(())
}

#[test]
#[timeout("240s")]
async fn mounted_create_failures_create_no_agent(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let agent = context(deps).await?;
    for mount in mounted_creates() {
        for (constructor, keyed, expected) in [
            ("invalid keyed", true, StatusCode::BAD_REQUEST),
            ("fail", false, StatusCode::INTERNAL_SERVER_ERROR),
        ] {
            let mut body = json!({"id": constructor});
            if keyed {
                body["keyed"] = json!(true);
            }
            let response = agent.post(mount.create).json(&body).send().await?;
            assert_eq!(response.status(), expected);
            assert!(!response.headers().contains_key("location"));
            if keyed {
                let would_create = derive_keyed_agent_id(
                    &agent.user,
                    &agent.component_id,
                    &agent_key!(mount.agent_type, constructor),
                )
                .await?;
                assert_not_created(&agent, would_create.agent_id.0).await?;
            }
        }
    }
    Ok(())
}

#[test]
#[timeout("240s")]
async fn query_selector_binds_existing_agents_and_forks(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let agent = context(deps).await?;
    let id = Uuid::new_v4().to_string();
    let route = SelectorRoute::query("selected-query");
    let original = existing_agent(&agent, "SelectedQueryAgent", &id).await?;
    set(&agent, &route.url(original, "set/11")).await?;
    let fork = agent
        .post(&route.url(original, "fork/37"))
        .send()
        .await?
        .error_for_status()?
        .json::<String>()
        .await?
        .parse::<Uuid>()?;
    state(&agent, &route.url(fork, "state"), 37).await?;
    state(&agent, &route.url(original, "state"), 11).await?;

    let chosen = existing_agent(&agent, "SelectedQueryAgent", &id).await?;
    state(&agent, &route.url(chosen, "state"), 0).await?;
    state(
        &agent,
        &format!("/selected-query/query?instance={chosen}&value=73"),
        73,
    )
    .await?;
    set(&agent, &route.url(chosen, "set/42")).await?;
    state(&agent, &route.url(chosen, "state"), 42).await?;
    state(&agent, &route.url(original, "state"), 11).await?;
    state(&agent, &route.url(fork, "state"), 37).await?;
    assert_eq!(
        status(&agent, Method::GET, "/selected-query/state").await?,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        status(
            &agent,
            Method::GET,
            &format!("/selected-query/state?instance={chosen}&unknown=1")
        )
        .await?,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        status(
            &agent,
            Method::GET,
            &format!("/selected-query/{id}/state?instance={chosen}")
        )
        .await?,
        StatusCode::NOT_FOUND
    );

    let unknown = unknown_agent(&agent, "SelectedQueryAgent").await?;
    for selector in [unknown, Uuid::new_v4()] {
        for (method, suffix) in [(Method::GET, "state"), (Method::POST, "set/5")] {
            assert_eq!(
                status(&agent, method, &route.url(selector, suffix)).await?,
                StatusCode::NOT_FOUND,
                "selector {selector} on {suffix}"
            );
        }
    }
    assert_not_created(&agent, unknown).await?;
    Ok(())
}

/// A selector mount and the answer to a request that omits the selector.
struct SelectorMount {
    agent_type: &'static str,
    route: SelectorRoute,
    omitted: &'static str,
    omitted_status: StatusCode,
}

#[test]
#[timeout("240s")]
async fn required_and_path_selectors_bind_existing_agents_and_never_create(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let agent = context(deps).await?;
    let id = Uuid::new_v4().to_string();
    let wrong_type = existing_agent(&agent, "SelectedQueryAgent", &id).await?;
    for mount in [
        SelectorMount {
            agent_type: "SelectedRequiredQueryAgent",
            route: SelectorRoute::query("selected-required-query"),
            omitted: "/selected-required-query/state",
            omitted_status: StatusCode::BAD_REQUEST,
        },
        SelectorMount {
            agent_type: "SelectedPathAgent",
            route: SelectorRoute::path("selected-path"),
            omitted: "/selected-path",
            omitted_status: StatusCode::NOT_FOUND,
        },
        SelectorMount {
            agent_type: "SelectedRequiredPathAgent",
            route: SelectorRoute::path("selected-required-path"),
            omitted: "/selected-required-path",
            omitted_status: StatusCode::NOT_FOUND,
        },
    ] {
        let route = &mount.route;
        let first = existing_agent(&agent, mount.agent_type, &id).await?;
        let second = existing_agent(&agent, mount.agent_type, &id).await?;
        set(&agent, &route.url(first, "set/21")).await?;
        set(&agent, &route.url(second, "set/34")).await?;
        state(&agent, &route.url(first, "state"), 21).await?;
        state(&agent, &route.url(second, "state"), 34).await?;

        let unknown = unknown_agent(&agent, mount.agent_type).await?;
        for selector in [unknown, wrong_type] {
            for (method, suffix) in [(Method::GET, "state"), (Method::POST, "set/8")] {
                let url = route.url(selector, suffix);
                assert_eq!(
                    status(&agent, method, &url).await?,
                    StatusCode::NOT_FOUND,
                    "{url}: selector {selector} on {suffix}"
                );
            }
        }
        assert_not_created(&agent, unknown).await?;

        assert_eq!(
            status(&agent, Method::GET, mount.omitted).await?,
            mount.omitted_status,
            "{}",
            mount.omitted
        );
    }
    Ok(())
}

#[test]
#[timeout("120s")]
async fn unbound_mounts_keep_their_identity_policy(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let agent = context(deps).await?;
    for (path, same) in [
        (
            format!("/durable-stream-agents/{}/instance", Uuid::new_v4()),
            true,
        ),
        ("/phantom-stream-agents/instance".into(), false),
        ("/ephemeral-stream-agents/instance".into(), false),
    ] {
        let first = agent
            .get(&path)
            .send()
            .await?
            .error_for_status()?
            .json::<String>()
            .await?;
        let unknown_selector = agent
            .get(&format!("{path}?instance={}", Uuid::new_v4()))
            .send()
            .await?;
        assert_eq!(unknown_selector.status(), StatusCode::BAD_REQUEST);
        let second = agent
            .get(&path)
            .send()
            .await?
            .error_for_status()?
            .json::<String>()
            .await?;
        assert_eq!(first == second, same, "unbound identity policy for {path}");
    }
    Ok(())
}

#[test]
#[timeout("120s")]
async fn unbound_mounts_ignore_the_idempotency_key(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let agent = context(deps).await?;
    // The gateway calls agents without a caller scope, so an idempotency key never joins two
    // requests: each request of a phantomAgent mount creates another durable agent without a
    // key, and each ephemeral request runs on an instance of its own.
    let phantom_type_id = agent_type_id(
        &agent.user,
        &component(&agent).await?,
        &AgentTypeName("PhantomStreamAgent".into()),
    )
    .await?;
    for path in [
        "/phantom-stream-agents/instance",
        "/ephemeral-stream-agents/instance",
    ] {
        let key = Uuid::new_v4().to_string();
        let mut results = Vec::new();
        for _ in 0..2 {
            results.push(
                agent
                    .get(path)
                    .header("idempotency-key", &key)
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<String>()
                    .await?
                    .parse::<Uuid>()?,
            );
        }
        assert_ne!(results[0], results[1], "{path}");
        if path.starts_with("/phantom") {
            for created in results {
                let created = AgentId(created);
                assert_eq!(created.type_id(), Some(phantom_type_id));
                let metadata = agent
                    .user
                    .get_worker_metadata(&OwnedAgentId::new(agent.env_id, &created))
                    .await?;
                assert_eq!(
                    metadata.agent_type_name,
                    Some(AgentTypeName("PhantomStreamAgent".into()))
                );
                assert_eq!(metadata.canonical_key, None);
            }
        }
    }
    Ok(())
}

async fn component(agent: &HttpTestContext) -> anyhow::Result<ComponentDto> {
    agent
        .user
        .get_latest_component_revision(&agent.component_id)
        .await
}

/// Creates an agent of `agent_type` without a key and returns its ID.
async fn existing_agent(
    agent: &HttpTestContext,
    agent_type: &str,
    id: &str,
) -> anyhow::Result<Uuid> {
    let created = create_agent(
        &agent.user,
        &component(agent).await?,
        &agent_key!(agent_type, id.to_string()),
    )
    .await?;
    Ok(created.agent_id.0)
}

/// An ID with the type tag of `agent_type` that no agent has.
async fn unknown_agent(agent: &HttpTestContext, agent_type: &str) -> anyhow::Result<Uuid> {
    let type_id = agent_type_id(
        &agent.user,
        &component(agent).await?,
        &AgentTypeName(agent_type.into()),
    )
    .await?;
    Ok(AgentId::random(type_id).0)
}

async fn assert_not_created(agent: &HttpTestContext, agent_id: Uuid) -> anyhow::Result<()> {
    assert!(
        !agent.agent_exists(&AgentId(agent_id)).await?,
        "a selector must not create agent {agent_id}"
    );
    Ok(())
}

async fn status(agent: &HttpTestContext, method: Method, path: &str) -> anyhow::Result<StatusCode> {
    Ok(agent.request(method, path).send().await?.status())
}

async fn read(agent: &HttpTestContext, path: &str, expected: Value) -> anyhow::Result<Response> {
    let response = agent.get(path).send().await?;
    assert_eq!(response.status(), StatusCode::OK);
    let offset = header(response.headers(), "stream-next-offset");
    assert_eq!(response.json::<Value>().await?, expected);
    let head = agent.head(path).send().await?;
    assert_eq!(header(head.headers(), "stream-next-offset"), offset);
    Ok(head)
}

/// The environment of the routes deployed on the domain of `agent`, from the registry.
async fn routed_environment_id(
    deps: &EnvBasedTestDependencies,
    agent: &HttpTestContext,
) -> anyhow::Result<EnvironmentId> {
    let registry = deps.registry_service();
    let mut client = RegistryServiceClient::connect(format!(
        "http://{}:{}",
        registry.grpc_host(),
        registry.grpc_port()
    ))
    .await?;
    let response = client
        .get_active_routes_for_domain(GetActiveRoutesForDomainRequest {
            domain: agent.host_header.to_str()?.to_owned(),
        })
        .await?
        .into_inner();
    let Some(get_active_routes_for_domain_response::Result::Success(response)) = response.result
    else {
        anyhow::bail!("failed to resolve deployed routes: {response:?}");
    };
    let routes: CompiledRoutes = response
        .compiled_routes
        .ok_or_else(|| anyhow::anyhow!("missing deployed routes"))?
        .try_into()
        .map_err(anyhow::Error::msg)?;
    Ok(routes.environment_id)
}

#[test]
#[timeout("240s")]
async fn selected_stream_put_with_an_unknown_selector_creates_nothing(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let agent = context(deps).await?;
    let base = "/selected-query/echo";
    let unknown = unknown_agent(&agent, "SelectedQueryAgent").await?;
    assert_eq!(
        status(&agent, Method::PUT, &selected(base, unknown)).await?,
        StatusCode::NOT_FOUND
    );
    assert_not_created(&agent, unknown).await?;
    Ok(())
}

#[test]
#[timeout("240s")]
async fn selected_stream_put_creates_a_manifest_at_the_selected_root(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let agent = context(deps).await?;
    let id = Uuid::new_v4().to_string();
    let base = "/selected-query/echo";
    let generated_root = existing_agent(&agent, "SelectedQueryAgent", &id).await?;
    let generated = agent.put(&selected(base, generated_root)).send().await?;
    assert_eq!(generated.status(), StatusCode::CREATED);
    let location = header(generated.headers(), "location");
    assert!(location.ends_with(&format!("?instance={generated_root}")));
    // The session lists its slots only once the agent prepares the queued invocation.
    let manifest = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let manifest = agent
                .get(&location)
                .send()
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
            if !manifest["streams"].as_array().unwrap().is_empty() {
                return Ok::<_, anyhow::Error>(manifest);
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await??;
    assert!(
        manifest["streams"]
            .as_array()
            .unwrap()
            .iter()
            .any(|slot| slot["name"] == "input")
    );
    assert_eq!(
        agent
            .get(location.split('?').next().unwrap())
            .send()
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    Ok(())
}

/// The stream paths and the selected roots shared by the phases of the stream root test.
struct StreamRoots {
    base: &'static str,
    source: String,
    fork_path: String,
    original: Uuid,
    p: Uuid,
    q: Uuid,
}

#[test]
#[timeout("240s")]
async fn selected_stream_roots_forks_receipts_and_links(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let agent = context(deps).await?;
    let id = Uuid::new_v4().to_string();
    let base = "/selected-query/echo";
    let p = existing_agent(&agent, "SelectedQueryAgent", &id).await?;
    let q = existing_agent(&agent, "SelectedQueryAgent", &id).await?;
    let original = existing_agent(&agent, "SelectedQueryAgent", &id).await?;
    let roots = StreamRoots {
        base,
        source: format!("{base}/invocations/{SESSION}/streams/input"),
        fork_path: format!("{base}/forks/branch/invocations/{SESSION}/streams/input"),
        original,
        p,
        q,
    };

    let p_cut = fork_each_root(&agent, &roots).await?;
    diverge_source_and_fork(&agent, &roots, &p_cut).await?;
    let environment_id = routed_environment_id(deps, &agent).await?;
    fork_by_known_fork_id(&agent, &roots, environment_id).await?;
    delete_source_and_fail_the_root(&agent, &roots, environment_id).await?;
    Ok(())
}

/// Creates the source stream of each root, forks it at its end twice and once with a different
/// body, and returns the fork offset of `P`.
async fn fork_each_root(agent: &HttpTestContext, roots: &StreamRoots) -> anyhow::Result<String> {
    let mut p_cut = String::new();
    for (root, label) in [(roots.original, "original"), (roots.p, "P"), (roots.q, "Q")] {
        let source_url = selected(&roots.source, root);
        let created = agent.put(&source_url).send().await?;
        assert_eq!(created.status(), StatusCode::CREATED);
        agent
            .post(&source_url)
            .json(&json!([label]))
            .send()
            .await?
            .error_for_status()?;
        let prefix = read(agent, &source_url, json!([label])).await?;
        let cut = header(prefix.headers(), "stream-next-offset");
        if root == roots.p {
            p_cut = cut.clone();
        }
        let fork_url = selected(&roots.fork_path, root);
        for expected_status in [StatusCode::CREATED, StatusCode::OK] {
            let response = fork_request(agent, &fork_url, &roots.source)
                .offset(&cut)
                .json(&json!([format!("fork-{label}")]))
                .send()
                .await?;
            assert_eq!(response.status(), expected_status);
            assert_eq!(header(response.headers(), "location"), fork_url);
        }
        let response = fork_request(agent, &fork_url, &roots.source)
            .offset(&cut)
            .json(&json!(["different"]))
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        read(agent, &fork_url, json!([label, format!("fork-{label}")])).await?;
    }
    Ok(p_cut)
}

/// Repeats the fork of `P` with an uppercase selector, appends to the source and the fork of `P`
/// apart, and forks the fork.
async fn diverge_source_and_fork(
    agent: &HttpTestContext,
    roots: &StreamRoots,
    p_cut: &str,
) -> anyhow::Result<()> {
    let p_fork = selected(&roots.fork_path, roots.p);
    let p_source = selected(&roots.source, roots.p);
    let uppercase = fork_request(
        agent,
        &format!(
            "{}?instance={}",
            roots.fork_path,
            roots.p.to_string().to_uppercase()
        ),
        &roots.source,
    )
    .offset(p_cut)
    .json(&json!(["fork-P"]))
    .send()
    .await?;
    assert_eq!(uppercase.status(), StatusCode::OK);
    assert_eq!(header(uppercase.headers(), "location"), p_fork);
    agent
        .post(&p_source)
        .json(&json!(["P-source-only"]))
        .send()
        .await?
        .error_for_status()?;
    agent
        .post(&p_fork)
        .json(&json!(["P-fork-only"]))
        .send()
        .await?
        .error_for_status()?;
    read(agent, &p_source, json!(["P", "P-source-only"])).await?;
    let branch = read(agent, &p_fork, json!(["P", "fork-P", "P-fork-only"])).await?;
    let nested_path = format!(
        "{}/forks/nested/invocations/{SESSION}/streams/input",
        roots.base
    );
    let nested_url = selected(&nested_path, roots.p);
    let nested = fork_request(agent, &nested_url, &roots.fork_path)
        .offset(&header(branch.headers(), "stream-next-offset"))
        .json(&json!(["nested-only"]))
        .send()
        .await?;
    assert_eq!(nested.status(), StatusCode::CREATED);
    assert_eq!(header(nested.headers(), "location"), nested_url);
    read(
        agent,
        &nested_url,
        json!(["P", "fork-P", "P-fork-only", "nested-only"]),
    )
    .await?;
    Ok(())
}

/// Reads the fork of `P` through the agent ID of the fork, and forks it from there without an
/// offset.
async fn fork_by_known_fork_id(
    agent: &HttpTestContext,
    roots: &StreamRoots,
    environment_id: EnvironmentId,
) -> anyhow::Result<()> {
    let known_fork = AgentId::durable_stream_fork(environment_id, AgentId(roots.p), "branch").0;
    read(
        agent,
        &selected(&roots.source, known_fork),
        json!(["P", "fork-P", "P-fork-only"]),
    )
    .await?;
    let direct_child_url = selected(
        &format!(
            "{}/forks/direct-child/invocations/{SESSION}/streams/input",
            roots.base
        ),
        known_fork,
    );
    let direct_child = fork_request(agent, &direct_child_url, &roots.source)
        .json(&json!(["direct-child"]))
        .send()
        .await?;
    assert_eq!(direct_child.status(), StatusCode::CREATED);
    read(
        agent,
        &direct_child_url,
        json!(["P", "fork-P", "P-fork-only", "direct-child"]),
    )
    .await?;
    Ok(())
}

/// Deletes the source stream of `P`, checks that the other streams stay readable, and waits for
/// the root `P` to fail.
async fn delete_source_and_fail_the_root(
    agent: &HttpTestContext,
    roots: &StreamRoots,
    environment_id: EnvironmentId,
) -> anyhow::Result<()> {
    let p_source = selected(&roots.source, roots.p);
    let p_fork = selected(&roots.fork_path, roots.p);
    let deleted = agent.delete(&p_source).send().await?;
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        agent.get(&p_source).send().await?.status(),
        StatusCode::GONE
    );
    read(
        agent,
        &selected(&roots.source, roots.original),
        json!(["original"]),
    )
    .await?;
    read(agent, &selected(&roots.source, roots.q), json!(["Q"])).await?;
    read(agent, &p_fork, json!(["P", "fork-P", "P-fork-only"])).await?;

    let selected_worker = &OwnedAgentId::new(environment_id, &AgentId(roots.p));
    within(
        FAILED_DEADLINE,
        format!("root {} to fail", roots.p),
        poll_until(
            FAILED_DEADLINE,
            POLL_INTERVAL,
            format!("root {} to fail", roots.p),
            || async move {
                let status = agent
                    .user
                    .get_worker_metadata(selected_worker)
                    .await?
                    .status;
                Ok(if status == AgentStatus::Failed {
                    Ok(())
                } else {
                    Err(format!("{status:?}"))
                })
            },
        ),
    )
    .await??;
    let failed = agent.put(&selected(roots.base, roots.p)).send().await?;
    assert_eq!(failed.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(failed.text().await?.contains("stream slot deleted"));
    Ok(())
}

#[test]
#[timeout("180s")]
async fn selected_phantom_signed_callback_stays_on_selected_identity(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let agent = context(deps).await?;
    let id = Uuid::new_v4();
    let route = SelectorRoute::query("selected-query");
    let p = existing_agent(&agent, "SelectedQueryAgent", &id.to_string()).await?;
    let original = existing_agent(&agent, "SelectedQueryAgent", &id.to_string()).await?;
    set(&agent, &route.url(original, "set/11")).await?;
    set(&agent, &route.url(p, "set/37")).await?;
    let gateway = agent.base_url.clone();
    let host = agent.host_header.clone();
    let server = LocalHttpServer::serve(Router::new().route(
        "/",
        post(move |body: Bytes| {
            let gateway = gateway.clone();
            let host = host.clone();
            async move {
                let body: Value = serde_json::from_slice(&body).unwrap();
                let mut url = reqwest::Url::parse(body["webhookUrl"].as_str().unwrap()).unwrap();
                url.set_host(gateway.host_str()).unwrap();
                url.set_port(gateway.port()).unwrap();
                let response = reqwest::Client::new()
                    .post(url)
                    .header("Host", host)
                    .json(&93)
                    .send()
                    .await
                    .unwrap();
                assert!(response.status().is_success());
                "ok"
            }
        }),
    ))
    .await?;
    let callback_server = server.url("/");
    let result = agent
        .post(&route.url(p, "webhook"))
        .json(&json!({"callback_server": callback_server}))
        .send()
        .await;
    drop(server);
    let response = result?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.json::<Value>().await?, json!(93));
    state(&agent, &route.url(p, "state"), 93).await?;
    state(&agent, &route.url(original, "state"), 11).await?;
    Ok(())
}
