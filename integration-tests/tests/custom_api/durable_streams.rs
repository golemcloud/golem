// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

use super::{assert_invocation_receipt, assert_no_invocation_receipt};
use crate::custom_api::http_test_context::{HttpTestContext, make_test_context};
use base64::Engine;
use golem_common::agent_key;
use golem_common::base_model::agent::AgentTypeName;
use golem_common::base_model::http_api_deployment::HttpApiDeploymentAgentOptions;
use golem_common::model::agent::OwnedAgentId;
use golem_common::model::durable_stream::StreamTerminalRecord;
use golem_common::model::oplog::{
    PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryWithIndex,
};
use golem_common::model::{AgentId, OplogIndex, PromiseId};
use golem_common::schema::FromSchema;
use golem_test_framework::config::EnvBasedTestDependencies;
use golem_test_framework::dsl::TestDsl;
use integration_tests::agents::derive_keyed_agent_id;
use pretty_assertions::assert_eq;
use reqwest::header::{ALLOW, CACHE_CONTROL, CONTENT_TYPE, ETAG, IF_NONE_MATCH};
use reqwest::{Method, StatusCode};
use serde_json::Value;
use std::time::{Duration, Instant};
use test_r::{define_matrix_dimension, inherit_test_dep, tag, test, test_dep, timeout};
use uuid::Uuid;

#[path = "durable_streams_client.rs"]
mod reference_client;

inherit_test_dep!(EnvBasedTestDependencies);
inherit_test_dep!(
    #[tagged_as("postgres")]
    EnvBasedTestDependencies
);
inherit_test_dep!(
    #[tagged_as("sqlite")]
    EnvBasedTestDependencies
);

async fn build_test_context(deps: &EnvBasedTestDependencies) -> HttpTestContext {
    make_test_context(
        deps,
        [
            "DurableStreamAgent",
            "EphemeralStreamAgent",
            "PhantomStreamAgent",
        ]
        .into_iter()
        .map(|name| {
            (
                AgentTypeName(name.to_string()),
                HttpApiDeploymentAgentOptions::default(),
            )
        })
        .collect(),
        "golem_it_agent_sdk_rust_release",
        "golem-it:agent-sdk-rust",
    )
    .await
    .unwrap()
}

#[test_dep(scope = PerWorker)]
async fn test_context(deps: &EnvBasedTestDependencies) -> HttpTestContext {
    build_test_context(deps).await
}

#[test_dep(scope = PerWorker, tagged_as = "postgres")]
async fn test_context_postgres(
    #[tagged_as("postgres")] deps: &EnvBasedTestDependencies,
) -> HttpTestContext {
    build_test_context(deps).await
}

#[test_dep(scope = PerWorker, tagged_as = "sqlite")]
async fn test_context_sqlite(
    #[tagged_as("sqlite")] deps: &EnvBasedTestDependencies,
) -> HttpTestContext {
    build_test_context(deps).await
}

define_matrix_dimension!(db: HttpTestContext -> "postgres", "sqlite");

fn stream_path(method: &str, session: &str, slot: &str) -> String {
    format!("/durable-stream-agents/ds3-{session}/{method}/invocations/{session}/streams/{slot}")
}

fn delayed_stream_path(method: &str, session: &str, slot: &str, delay_ms: u64) -> String {
    format!("{}?delay_ms={delay_ms}", stream_path(method, session, slot))
}

fn native_string(value: impl Into<String>) -> Value {
    serde_json::json!({"kind": "string", "value": value.into()})
}

fn native_constructor_id(value: impl Into<String>) -> Value {
    serde_json::json!({
        "kind": "record",
        "value": {"fields": [native_string(value)]}
    })
}

fn native_input_stream(provisional_ref: Uuid) -> Value {
    serde_json::json!({
        "kind": "record",
        "value": {"fields": [{
            "kind": "stream",
            "value": {"provisionalRef": provisional_ref}
        }]}
    })
}

fn header(response: &reqwest::Response, name: &str) -> String {
    response
        .headers()
        .get(name)
        .unwrap_or_else(|| panic!("missing {name} header"))
        .to_str()
        .unwrap()
        .to_string()
}

async fn create(agent: &HttpTestContext, path: &str) -> anyhow::Result<reqwest::Response> {
    Ok(agent.client.put(agent.base_url.join(path)?).send().await?)
}

fn stream_terminals(
    history: Vec<PublicOplogEntryWithIndex>,
) -> anyhow::Result<Vec<(OplogIndex, StreamTerminalRecord)>> {
    history
        .into_iter()
        .filter_map(|entry| match entry.entry {
            PublicOplogEntry::StreamTerminal(params) => Some(
                StreamTerminalRecord::from_value(params.record.value())
                    .map(|record| (entry.oplog_index, record))
                    .map_err(anyhow::Error::msg),
            ),
            _ => None,
        })
        .collect()
}

async fn wait_for_closed(agent: &HttpTestContext, path: &str) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let response = agent.client.head(agent.base_url.join(path)?).send().await?;
            assert_eq!(response.status(), StatusCode::OK);
            if response
                .headers()
                .get("stream-closed")
                .is_some_and(|value| value == "true")
            {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?
}

async fn observations(agent: &HttpTestContext, id: &str) -> anyhow::Result<Vec<u64>> {
    let response = agent
        .client
        .put(
            agent
                .base_url
                .join(&format!("/durable-stream-agents/{id}/observations"))?,
        )
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    response
        .json::<Vec<String>>()
        .await?
        .into_iter()
        .map(|value| value.parse().map_err(Into::into))
        .collect()
}

async fn wait_for_observations(
    agent: &HttpTestContext,
    id: &str,
    expected: &[u64],
) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let actual = observations(agent, id).await?;
            if actual == expected {
                return Ok::<_, anyhow::Error>(());
            }
            eprintln!("waiting for observations {expected:?}, current value is {actual:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?
}

fn echo_stream_path(session: &str, slot: &str) -> String {
    format!("/durable-stream-agents/ds3-{session}/echo/invocations/{session}/streams/{slot}")
}

fn echo_fork_stream_path(session: &str, fork: &str, slot: &str) -> String {
    format!(
        "/durable-stream-agents/ds3-{session}/echo/forks/{fork}/invocations/{session}/streams/{slot}"
    )
}

fn assert_transparent_fork(response: &reqwest::Response) {
    for name in [
        "stream-forked-from",
        "stream-fork-offset",
        "stream-fork-sub-offset",
    ] {
        assert!(!response.headers().contains_key(name));
    }
}

async fn append_json(
    agent: &HttpTestContext,
    path: &str,
    value: Value,
    close: bool,
) -> anyhow::Result<reqwest::Response> {
    let mut request = agent
        .client
        .post(agent.base_url.join(path)?)
        .header(CONTENT_TYPE, "application/json")
        .json(&value);
    if close {
        request = request.header("stream-closed", "true");
    }
    Ok(request.send().await?)
}

async fn append_bytes(
    agent: &HttpTestContext,
    path: &str,
    content_type: &str,
    value: impl Into<reqwest::Body>,
    close: bool,
) -> anyhow::Result<reqwest::Response> {
    Ok(agent
        .client
        .post(agent.base_url.join(path)?)
        .header(CONTENT_TYPE, content_type)
        .header("stream-closed", close.to_string())
        .body(value)
        .send()
        .await?)
}

#[test]
#[tag(gol_102)]
#[timeout("120s")]
async fn string_stream_rejects_text_content_type_at_deployment(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let error = make_test_context(
        deps,
        vec![(
            AgentTypeName("InvalidDurableStreamAgent".to_string()),
            HttpApiDeploymentAgentOptions::default(),
        )],
        "golem_it_agent_sdk_rust_release",
        "golem-it:agent-sdk-rust",
    )
    .await
    .expect_err("text/plain on stream<string> must fail deployment");
    let message = format!("{error:#}");
    assert!(
        message.contains("Durable Streams JSON slot 'input' must use application/json"),
        "unexpected error: {message}"
    );
    Ok(())
}

#[test]
#[tag(gol_102)]
#[timeout("180s")]
async fn customized_json_routes_apply_aliases_and_route_local_load_limits(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let session = Uuid::new_v4().to_string();
    let base = format!("/durable-stream-agents/ds3-{session}/custom-echo/invocations/{session}");
    let input = format!("{base}/streams/messages");
    let output = format!("{base}/streams/responses");
    // An agent runs one invocation at a time, and the primary session's open input keeps its
    // invocation running, so the secondary session uses an agent of its own to become ready.
    let secondary_base = format!(
        "/durable-stream-agents/ds3-{session}-secondary/custom-echo-secondary/invocations/{session}"
    );
    let secondary_input = format!("{secondary_base}/streams/secondary-messages");
    let secondary_output = format!("{secondary_base}/streams/secondary-responses");

    assert_eq!(create(agent, &input).await?.status(), StatusCode::CREATED);
    assert_eq!(
        agent
            .client
            .head(agent.base_url.join(&input)?)
            .send()
            .await?
            .status(),
        StatusCode::OK
    );
    let first = append_json(agent, &input, serde_json::json!("héllo 🌍"), false).await?;
    assert_eq!(first.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        append_json(agent, &input, serde_json::json!("rate-limited"), false)
            .await?
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    for value in ["secondary-1", "secondary-2"] {
        assert_eq!(
            append_json(agent, &secondary_input, serde_json::json!(value), false)
                .await?
                .status(),
            StatusCode::NO_CONTENT,
            "a separate route family has its own session and append budget"
        );
    }
    assert_eq!(
        append_json(
            agent,
            &secondary_input,
            serde_json::json!("secondary-rate-limited"),
            false,
        )
        .await?
        .status(),
        StatusCode::TOO_MANY_REQUESTS
    );

    let secondary_live_url = agent
        .base_url
        .join(&format!("{secondary_input}?offset=now&live=sse"))?;
    let secondary_reader = agent.client.get(secondary_live_url).send().await?;
    assert_eq!(secondary_reader.status(), StatusCode::OK);
    let live_url = agent
        .base_url
        .join(&format!("{input}?offset=now&live=sse"))?;
    let first_reader = agent.client.get(live_url.clone()).send().await?;
    assert_eq!(first_reader.status(), StatusCode::OK);
    let rejected_reader = agent.client.get(live_url).send().await?;
    assert_eq!(rejected_reader.status(), StatusCode::TOO_MANY_REQUESTS);
    drop((first_reader, secondary_reader));

    for canonical in ["input", "$result"] {
        assert_eq!(
            agent
                .client
                .get(
                    agent
                        .base_url
                        .join(&format!("{base}/streams/{canonical}"))?
                )
                .send()
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
    }

    let manifest = agent
        .client
        .get(agent.base_url.join(&base)?)
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert_eq!(
        manifest["streams"],
        serde_json::json!([
            {
                "name": "messages",
                "contentType": "application/json",
                "nextOffset": manifest["streams"][0]["nextOffset"],
                "closed": false,
                "cancelled": false,
                "deleted": false
            },
            {
                "name": "responses",
                "contentType": "application/json",
                "nextOffset": manifest["streams"][1]["nextOffset"],
                "closed": false,
                "cancelled": false,
                "deleted": false
            }
        ])
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    for path in [&input, &secondary_input] {
        assert_eq!(
            agent
                .client
                .post(agent.base_url.join(path)?)
                .header("stream-closed", "true")
                .send()
                .await?
                .status(),
            StatusCode::NO_CONTENT
        );
    }
    for (path, expected) in [
        (&output, serde_json::json!(["héllo 🌍"])),
        (
            &secondary_output,
            serde_json::json!(["secondary-1", "secondary-2"]),
        ),
    ] {
        wait_for_closed(agent, path).await?;
        let response = agent.client.get(agent.base_url.join(path)?).send().await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.json::<Value>().await?, expected);
    }

    let openapi = agent
        .client
        .get(agent.base_url.join("/openapi.json")?)
        .send()
        .await?
        .json::<Value>()
        .await?;
    let paths = &openapi["paths"];
    assert!(
        paths["/durable-stream-agents/{id}/custom-echo/invocations/{session}/streams/input"]
            .is_null()
    );
    let input_path =
        &paths["/durable-stream-agents/{id}/custom-echo/invocations/{session}/streams/messages"];
    assert!(input_path["post"].is_object());
    assert!(input_path["delete"].is_object());
    assert!(input_path["get"]["responses"]["429"].is_object());
    assert!(input_path["get"]["responses"]["503"].is_object());
    assert_eq!(
        input_path["get"]["responses"]["200"]["content"]["application/json"]["schema"]["type"],
        "array"
    );
    assert_eq!(
        input_path["get"]["responses"]["200"]["content"]["application/json"]["schema"]["items"]["type"],
        "string"
    );
    assert_eq!(
        input_path["x-golem-stream-slot"]["content-type"],
        "application/json"
    );
    assert!(
        paths["/durable-stream-agents/{id}/custom-echo/invocations/{session}"]["delete"]
            .is_object()
    );
    Ok(())
}

#[test]
#[tag(gol_102)]
#[timeout("180s")]
async fn customized_byte_routes_preserve_mime_sse_and_byte_exact_forks(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    const MIME: &str = "application/vnd.golem.events";
    let session = Uuid::new_v4().to_string();
    let route = format!("/durable-stream-agents/ds3-{session}/custom-bytes");
    let base = format!("{route}/invocations/{session}");
    let input = format!("{base}/streams/uploads");
    let output = format!("{base}/streams/events");

    let first = append_bytes(agent, &input, MIME, &b"A"[..], false).await?;
    assert_eq!(first.status(), StatusCode::NO_CONTENT);
    let fork_offset = header(&first, "stream-next-offset");
    assert_eq!(
        append_bytes(agent, &input, MIME, &b"\xe2\x82\xacZ"[..], true)
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    wait_for_closed(agent, &output).await?;
    let read = agent
        .client
        .get(agent.base_url.join(&output)?)
        .send()
        .await?;
    assert_eq!(read.status(), StatusCode::OK);
    assert_eq!(header(&read, CONTENT_TYPE.as_str()), MIME);
    assert_eq!(read.bytes().await?.as_ref(), b"A\xe2\x82\xacZ");

    let manifest = agent
        .client
        .get(agent.base_url.join(&base)?)
        .send()
        .await?
        .json::<Value>()
        .await?;
    let slots = manifest["streams"].as_array().expect("stream manifest");
    assert_eq!(slots.len(), 2);
    for name in ["uploads", "events"] {
        let slot = slots
            .iter()
            .find(|slot| slot["name"] == name)
            .unwrap_or_else(|| panic!("missing public slot {name}"));
        assert_eq!(slot["contentType"], MIME);
    }

    let sse = agent
        .client
        .get(agent.base_url.join(&format!("{output}?live=sse"))?)
        .send()
        .await?;
    assert_eq!(header(&sse, CONTENT_TYPE.as_str()), "text/event-stream");
    assert_eq!(header(&sse, "stream-sse-data-encoding"), "base64");
    let sse_body = sse.text().await?;
    let mut decoded = Vec::new();
    for encoded in sse_data_events(&sse_body) {
        decoded.extend(base64::engine::general_purpose::STANDARD.decode(encoded)?);
    }
    assert_eq!(decoded, b"A\xe2\x82\xacZ");

    let fork = format!("{route}/forks/inside-utf8/invocations/{session}/streams/uploads");
    let created = agent
        .client
        .put(agent.base_url.join(&fork)?)
        .header("stream-forked-from", &input)
        .header("stream-fork-offset", fork_offset)
        .header("stream-fork-sub-offset", "2")
        .header("stream-closed", "true")
        .header(CONTENT_TYPE, MIME)
        .send()
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let fork_read = agent.client.get(agent.base_url.join(&fork)?).send().await?;
    assert_eq!(header(&fork_read, CONTENT_TYPE.as_str()), MIME);
    assert_eq!(fork_read.bytes().await?.as_ref(), b"A\xe2\x82");
    assert_eq!(
        agent
            .client
            .get(agent.base_url.join(&format!("{base}/streams/input"))?)
            .send()
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        agent
            .client
            .get(agent.base_url.join(&format!("{base}/streams/$result"))?)
            .send()
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );

    let openapi = agent
        .client
        .get(agent.base_url.join("/openapi.json")?)
        .send()
        .await?
        .json::<Value>()
        .await?;
    let paths = &openapi["paths"];
    for name in ["uploads", "events"] {
        let item = &paths[format!(
            "/durable-stream-agents/{{id}}/custom-bytes/invocations/{{session}}/streams/{name}"
        )];
        assert_eq!(item["x-golem-stream-slot"]["name"], name);
        assert_eq!(item["x-golem-stream-slot"]["content-type"], MIME);
        assert_eq!(item["x-golem-stream-slot"]["representation"], "bytes");
        assert!(item["delete"].is_object());
        assert_eq!(
            item["get"]["responses"]["200"]["content"][MIME]["schema"]["format"],
            "binary"
        );
    }
    assert!(
        paths["/durable-stream-agents/{id}/custom-bytes/invocations/{session}"]["delete"]
            .is_object()
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn empty_prefix_forks_retain_acceptance_and_execute_independently(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    for populated in [false, true] {
        let session = Uuid::new_v4().to_string();
        let source = echo_stream_path(&session, "input");
        let fork = echo_fork_stream_path(&session, "empty-prefix", "input");
        assert_eq!(create(agent, &source).await?.status(), StatusCode::CREATED);
        let empty = agent
            .client
            .head(agent.base_url.join(&source)?)
            .send()
            .await?;
        let origin = header(&empty, "stream-next-offset");
        if populated {
            assert_eq!(
                append_json(agent, &source, serde_json::json!("source-only"), true)
                    .await?
                    .status(),
                StatusCode::NO_CONTENT
            );
        }
        let mut request = agent
            .client
            .put(agent.base_url.join(&fork)?)
            .header("stream-forked-from", &source);
        if populated {
            request = request.header("stream-fork-offset", origin);
        }
        let created = request.send().await?;
        assert_eq!(
            created.status(),
            StatusCode::CREATED,
            "{}",
            created.text().await?
        );
        let prefix = agent.client.get(agent.base_url.join(&fork)?).send().await?;
        assert_eq!(prefix.json::<Value>().await?, serde_json::json!([]));
        assert_eq!(
            append_json(agent, &fork, serde_json::json!(["fork-only"]), true)
                .await?
                .status(),
            StatusCode::NO_CONTENT
        );
        let output = echo_fork_stream_path(&session, "empty-prefix", "output");
        wait_for_closed(agent, &output).await?;
        let output = agent
            .client
            .get(agent.base_url.join(&output)?)
            .send()
            .await?;
        assert_eq!(
            output.json::<Value>().await?,
            serde_json::json!(["fork-only"])
        );
        let source_read = agent
            .client
            .get(agent.base_url.join(&source)?)
            .send()
            .await?;
        assert_eq!(
            source_read.json::<Value>().await?,
            if populated {
                serde_json::json!(["source-only"])
            } else {
                serde_json::json!([])
            }
        );
        if !populated {
            let closed = agent
                .client
                .post(agent.base_url.join(&source)?)
                .header("stream-closed", "true")
                .send()
                .await?;
            assert_eq!(closed.status(), StatusCode::NO_CONTENT);
        }
    }
    Ok(())
}

#[test]
#[timeout("180s")]
async fn json_forks_share_a_prefix_and_then_diverge_independently(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let session = Uuid::new_v4().to_string();
    let source = echo_stream_path(&session, "input");
    let source_output = echo_stream_path(&session, "output");
    let fork = echo_fork_stream_path(&session, "branch", "input");
    let fork_output = echo_fork_stream_path(&session, "branch", "output");

    assert_eq!(
        append_json(agent, &fork, serde_json::json!("must-not-create"), false)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        append_json(
            agent,
            &source,
            serde_json::json!(["shared-1", "shared-2"]),
            false
        )
        .await?
        .status(),
        StatusCode::NO_CONTENT
    );
    let prefix = agent
        .client
        .get(agent.base_url.join(&source)?)
        .send()
        .await?;
    assert_eq!(prefix.status(), StatusCode::OK);
    let fork_offset = header(&prefix, "stream-next-offset");
    assert_eq!(
        prefix.json::<Value>().await?,
        serde_json::json!(["shared-1", "shared-2"])
    );

    let created = agent
        .client
        .put(agent.base_url.join(&fork)?)
        .header("stream-forked-from", &source)
        .header("stream-fork-offset", &fork_offset)
        .json(&serde_json::json!(["fork-1", "fork-2"]))
        .send()
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    assert_eq!(header(&created, "location"), fork);
    assert_transparent_fork(&created);

    let repeated = agent
        .client
        .put(agent.base_url.join(&fork)?)
        .header("stream-forked-from", &source)
        .header("stream-fork-offset", &fork_offset)
        .json(&serde_json::json!(["fork-1", "fork-2"]))
        .send()
        .await?;
    assert_eq!(repeated.status(), StatusCode::OK);
    assert_transparent_fork(&repeated);
    let fork_head = agent
        .client
        .head(agent.base_url.join(&fork)?)
        .send()
        .await?;
    assert_eq!(fork_head.status(), StatusCode::OK);
    assert_transparent_fork(&fork_head);
    assert!(fork_head.bytes().await?.is_empty());

    let source_only = append_json(agent, &source, serde_json::json!("source-only"), false).await?;
    assert_eq!(source_only.status(), StatusCode::NO_CONTENT);
    let different_offset = header(&source_only, "stream-next-offset");
    assert_eq!(
        agent
            .client
            .put(agent.base_url.join(&fork)?)
            .header("stream-forked-from", &source)
            .header("stream-fork-offset", different_offset)
            .json(&serde_json::json!(["fork-1", "fork-2"]))
            .send()
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        append_json(agent, &fork, serde_json::json!("fork-only"), false)
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );

    let fork_read = agent.client.get(agent.base_url.join(&fork)?).send().await?;
    assert_eq!(fork_read.status(), StatusCode::OK);
    assert_transparent_fork(&fork_read);
    let nested_offset = header(&fork_read, "stream-next-offset");
    assert_eq!(
        fork_read.json::<Value>().await?,
        serde_json::json!(["shared-1", "shared-2", "fork-1", "fork-2", "fork-only"])
    );

    let nested = echo_fork_stream_path(&session, "nested", "input");
    let nested_created = agent
        .client
        .put(agent.base_url.join(&nested)?)
        .header("stream-forked-from", &fork)
        .header("stream-fork-offset", &nested_offset)
        .header("stream-closed", "true")
        .json(&serde_json::json!(["nested-only"]))
        .send()
        .await?;
    assert_eq!(nested_created.status(), StatusCode::CREATED);
    assert_transparent_fork(&nested_created);

    assert_eq!(
        append_json(agent, &fork, serde_json::json!("fork-after-nested"), true)
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        append_json(agent, &source, serde_json::json!("source-last"), true)
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );

    let nested_read = agent
        .client
        .get(agent.base_url.join(&nested)?)
        .send()
        .await?;
    assert_eq!(nested_read.status(), StatusCode::OK);
    assert_transparent_fork(&nested_read);
    assert_eq!(header(&nested_read, "stream-closed"), "true");
    assert_eq!(
        nested_read.json::<Value>().await?,
        serde_json::json!([
            "shared-1",
            "shared-2",
            "fork-1",
            "fork-2",
            "fork-only",
            "nested-only"
        ])
    );

    for (path, expected) in [
        (
            &source,
            serde_json::json!(["shared-1", "shared-2", "source-only", "source-last"]),
        ),
        (
            &fork,
            serde_json::json!([
                "shared-1",
                "shared-2",
                "fork-1",
                "fork-2",
                "fork-only",
                "fork-after-nested"
            ]),
        ),
    ] {
        let response = agent.client.get(agent.base_url.join(path)?).send().await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.json::<Value>().await?, expected);
    }
    wait_for_closed(agent, &source_output).await?;
    wait_for_closed(agent, &fork_output).await?;
    assert_eq!(
        agent
            .client
            .get(agent.base_url.join(&fork_output)?)
            .send()
            .await?
            .json::<Value>()
            .await?,
        serde_json::json!([
            "shared-1",
            "shared-2",
            "fork-1",
            "fork-2",
            "fork-only",
            "fork-after-nested"
        ])
    );

    let fork_manifest =
        format!("/durable-stream-agents/ds3-{session}/echo/forks/branch/invocations/{session}");
    let manifest = agent
        .client
        .get(agent.base_url.join(&fork_manifest)?)
        .send()
        .await?;
    assert_eq!(manifest.status(), StatusCode::OK);
    let manifest = manifest.json::<Value>().await?;
    assert_eq!(manifest["fork"]["sourcePath"], source);
    assert_eq!(manifest["fork"]["forkOffset"], fork_offset);
    assert_eq!(manifest["fork"]["subOffset"], 0);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn closed_output_can_be_forked_but_remains_externally_read_only(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let session = Uuid::new_v4().to_string();
    let input = echo_stream_path(&session, "input");
    let source = echo_stream_path(&session, "output");
    assert_eq!(
        append_json(agent, &input, serde_json::json!(["one", "two"]), true)
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    wait_for_closed(agent, &source).await?;
    let source_read = agent
        .client
        .get(agent.base_url.join(&source)?)
        .send()
        .await?;
    assert_eq!(source_read.status(), StatusCode::OK);
    let fork_offset = header(&source_read, "stream-next-offset");
    assert_eq!(
        source_read.json::<Value>().await?,
        serde_json::json!(["one", "two"])
    );

    let fork = echo_fork_stream_path(&session, "output-copy", "output");
    let created = agent
        .client
        .put(agent.base_url.join(&fork)?)
        .header("stream-forked-from", &source)
        .send()
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    assert_transparent_fork(&created);
    let read = agent.client.get(agent.base_url.join(&fork)?).send().await?;
    assert_eq!(read.status(), StatusCode::OK);
    assert_transparent_fork(&read);
    assert_eq!(
        read.json::<Value>().await?,
        serde_json::json!(["one", "two"])
    );

    let explicit = echo_fork_stream_path(&session, "explicit-terminal", "output");
    let created = agent
        .client
        .put(agent.base_url.join(&explicit)?)
        .header("stream-forked-from", &source)
        .header("stream-fork-offset", &fork_offset)
        .send()
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let manifest_path = format!(
        "/durable-stream-agents/ds3-{session}/echo/forks/output-copy/invocations/{session}"
    );
    let manifest = agent
        .client
        .get(agent.base_url.join(&manifest_path)?)
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert_eq!(manifest["fork"]["forkOffset"], fork_offset);

    let post = append_json(agent, &fork, serde_json::json!("forbidden"), false).await?;
    assert_eq!(post.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(header(&post, ALLOW.as_str()), "PUT, HEAD, GET, DELETE");
    Ok(())
}

#[test]
#[timeout("120s")]
async fn fork_rejects_a_tombstoned_source_and_supports_byte_suboffsets(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let tombstone_session = Uuid::new_v4().to_string();
    let tombstoned = echo_stream_path(&tombstone_session, "input");
    assert_eq!(
        append_json(agent, &tombstoned, serde_json::json!("retained"), false)
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    let read = agent
        .client
        .get(agent.base_url.join(&tombstoned)?)
        .send()
        .await?;
    let tombstone_offset = header(&read, "stream-next-offset");
    assert_eq!(
        agent
            .client
            .delete(agent.base_url.join(&tombstoned)?)
            .send()
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    let rejected = echo_fork_stream_path(&tombstone_session, "too-late", "input");
    assert_eq!(
        agent
            .client
            .put(agent.base_url.join(&rejected)?)
            .header("stream-forked-from", &tombstoned)
            .header("stream-fork-offset", tombstone_offset)
            .send()
            .await?
            .status(),
        StatusCode::CONFLICT
    );

    let session = Uuid::new_v4().to_string();
    let base =
        format!("/durable-stream-agents/ds3-{session}/echo-bytes/invocations/{session}/streams");
    let source = format!("{base}/input");
    let append = agent
        .client
        .post(agent.base_url.join(&source)?)
        .header(CONTENT_TYPE, "application/octet-stream")
        .body(&b"abc"[..])
        .send()
        .await?;
    assert_eq!(append.status(), StatusCode::NO_CONTENT);
    let source_read = agent
        .client
        .get(agent.base_url.join(&source)?)
        .send()
        .await?;
    assert_eq!(source_read.status(), StatusCode::OK);
    let fork_offset = header(&source_read, "stream-next-offset");
    assert_eq!(source_read.bytes().await?.as_ref(), b"abc");
    let append = agent
        .client
        .post(agent.base_url.join(&source)?)
        .header(CONTENT_TYPE, "application/octet-stream")
        .body(&b"def"[..])
        .send()
        .await?;
    assert_eq!(append.status(), StatusCode::NO_CONTENT);

    let fork = format!(
        "/durable-stream-agents/ds3-{session}/echo-bytes/forks/partial/invocations/{session}/streams/input"
    );
    let created = agent
        .client
        .put(agent.base_url.join(&fork)?)
        .header("stream-forked-from", &source)
        .header("stream-fork-offset", &fork_offset)
        .header("stream-fork-sub-offset", "2")
        .header(CONTENT_TYPE, "application/octet-stream")
        .header("stream-closed", "true")
        .send()
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    assert_transparent_fork(&created);
    let fork_read = agent.client.get(agent.base_url.join(&fork)?).send().await?;
    assert_eq!(fork_read.status(), StatusCode::OK);
    assert_transparent_fork(&fork_read);
    assert_eq!(header(&fork_read, "stream-closed"), "true");
    assert_eq!(fork_read.bytes().await?.as_ref(), b"abcde");
    assert_eq!(
        agent
            .client
            .delete(agent.base_url.join(&fork)?)
            .send()
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    let recreated = agent
        .client
        .put(agent.base_url.join(&fork)?)
        .header("stream-forked-from", &source)
        .header("stream-fork-offset", &fork_offset)
        .header("stream-fork-sub-offset", "2")
        .header(CONTENT_TYPE, "application/octet-stream")
        .header("stream-closed", "true")
        .send()
        .await?;
    assert_eq!(recreated.status(), StatusCode::CONFLICT);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn post_input_accepts_json_batches_and_is_idempotently_closed(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let session = Uuid::new_v4().to_string();
    let input = echo_stream_path(&session, "input");
    let output = echo_stream_path(&session, "output");

    let batch = append_json(agent, &input, serde_json::json!(["a", "b"]), false).await?;
    assert_eq!(batch.status(), StatusCode::NO_CONTENT);
    assert_invocation_receipt(agent, &batch).await?;
    assert!(!batch.headers().contains_key("stream-closed"));
    let first_offset = header(&batch, "stream-next-offset");
    let single = append_json(agent, &input, serde_json::json!("c"), false).await?;
    assert_eq!(single.status(), StatusCode::NO_CONTENT);
    assert_no_invocation_receipt(&single);
    assert!(header(&single, "stream-next-offset") > first_offset);

    for value in ["true", "TRUE"] {
        let closed = agent
            .client
            .post(agent.base_url.join(&input)?)
            .header("stream-closed", value)
            .send()
            .await?;
        assert_eq!(closed.status(), StatusCode::NO_CONTENT);
        assert_eq!(header(&closed, "stream-closed"), "true");
    }
    wait_for_closed(agent, &output).await?;
    let echoed = agent
        .client
        .get(agent.base_url.join(&output)?)
        .send()
        .await?;
    assert_eq!(echoed.status(), StatusCode::OK);
    assert_eq!(
        echoed.json::<Value>().await?,
        serde_json::json!(["a", "b", "c"])
    );

    let read_only = agent
        .client
        .post(agent.base_url.join(&output)?)
        .json(&serde_json::json!("no"))
        .send()
        .await?;
    assert_eq!(read_only.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(header(&read_only, ALLOW.as_str()), "PUT, HEAD, GET, DELETE");

    assert_eq!(
        agent
            .client
            .delete(agent.base_url.join(&input)?)
            .send()
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        append_json(agent, &input, serde_json::json!("gone"), false)
            .await?
            .status(),
        StatusCode::GONE
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn post_input_frames_binary_batches_and_json_records(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let binary_session = Uuid::new_v4().to_string();
    let binary_base = format!(
        "/durable-stream-agents/ds3-{binary_session}/echo-bytes/invocations/{binary_session}/streams"
    );
    let binary_input = format!("{binary_base}/input");
    let binary_output = format!("{binary_base}/$result");
    for (bytes, close) in [(&b"\x00\x01\xfe"[..], false), (&b"hello\xff"[..], true)] {
        let response = agent
            .client
            .post(agent.base_url.join(&binary_input)?)
            .header(CONTENT_TYPE, "application/octet-stream")
            .header("stream-closed", close.to_string())
            .body(bytes)
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }
    wait_for_closed(agent, &binary_output).await?;
    let response = agent
        .client
        .get(agent.base_url.join(&binary_output)?)
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.bytes().await?.as_ref(), b"\x00\x01\xfehello\xff");

    let record_session = Uuid::new_v4().to_string();
    let record_base = format!(
        "/durable-stream-agents/ds3-{record_session}/echo-records/invocations/{record_session}/streams"
    );
    let record_input = format!("{record_base}/input");
    let record_output = format!("{record_base}/$result");
    assert_eq!(
        append_json(
            agent,
            &record_input,
            serde_json::json!({"name": "one", "number": 1}),
            false,
        )
        .await?
        .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        append_json(
            agent,
            &record_input,
            serde_json::json!([
                {"name": "two", "number": 2},
                {"name": "three", "number": 3}
            ]),
            false,
        )
        .await?
        .status(),
        StatusCode::NO_CONTENT
    );
    let invalid = append_json(
        agent,
        &record_input,
        serde_json::json!([
            {"name": "must-not-append", "number": 4},
            {"name": "invalid", "number": "not-a-number"}
        ]),
        false,
    )
    .await?;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    let problem = invalid.text().await?;
    assert!(problem.contains("$[1]"), "missing item path: {problem}");
    assert!(
        problem.contains("number"),
        "missing field path/detail: {problem}"
    );
    let close = agent
        .client
        .post(agent.base_url.join(&record_input)?)
        .header("stream-closed", "true")
        .send()
        .await?;
    assert_eq!(close.status(), StatusCode::NO_CONTENT);
    wait_for_closed(agent, &record_output).await?;
    let records = agent
        .client
        .get(agent.base_url.join(&record_output)?)
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert_eq!(
        records,
        serde_json::json!([
            {"name": "one", "number": 1},
            {"name": "two", "number": 2},
            {"name": "three", "number": 3}
        ])
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn post_input_requires_explicit_body_arguments_before_lazy_start(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let session = Uuid::new_v4().to_string();
    let base = format!("/durable-stream-agents/ds3-{session}/prefixed/invocations/{session}");
    let input = format!("{base}/streams/input");
    let output = format!("{base}/streams/$result");
    let rejected = append_json(agent, &input, serde_json::json!("value"), false).await?;
    assert_eq!(rejected.status(), StatusCode::NOT_FOUND);
    let problem = rejected.text().await?;
    assert!(
        problem.contains("PUT"),
        "missing PUT instruction: {problem}"
    );
    assert!(problem.contains(&base), "missing session URL: {problem}");

    let created = agent
        .client
        .put(agent.base_url.join(&base)?)
        .json(&serde_json::json!({"prefix": "prefix:"}))
        .send()
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    assert_eq!(
        append_json(agent, &input, serde_json::json!("value"), true)
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    wait_for_closed(agent, &output).await?;
    assert_eq!(
        agent
            .client
            .get(agent.base_url.join(&output)?)
            .send()
            .await?
            .json::<Value>()
            .await?,
        serde_json::json!(["prefix:value"])
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn post_input_validates_body_content_type_and_control_headers(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let session = Uuid::new_v4().to_string();
    let input = echo_stream_path(&session, "input");
    let url = agent.base_url.join(&input)?;

    for request in [
        agent
            .client
            .post(url.clone())
            .body("\"missing content type\""),
        agent
            .client
            .post(url.clone())
            .header(CONTENT_TYPE, "application/json")
            .body("not json"),
        agent
            .client
            .post(url.clone())
            .header(CONTENT_TYPE, "application/json")
            .body("[]"),
        agent.client.post(url.clone()),
    ] {
        assert_eq!(request.send().await?.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(
        agent
            .client
            .post(url.clone())
            .header(CONTENT_TYPE, "application/octet-stream")
            .body("x")
            .send()
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        agent
            .client
            .post(url.clone())
            .header(CONTENT_TYPE, "application/json")
            .body(vec![b'x'; 1024 * 1024 + 1])
            .send()
            .await?
            .status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(
        agent
            .client
            .post(url.clone())
            .json(&vec!["tiny"; 4097])
            .send()
            .await?
            .status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    let ignored_close = append_json(agent, &input, serde_json::json!("open"), false).await?;
    assert_eq!(ignored_close.status(), StatusCode::NO_CONTENT);
    let ignored_close = agent
        .client
        .post(url)
        .header(CONTENT_TYPE, "application/json")
        .header("stream-closed", "yes")
        .body("\"still-open\"")
        .send()
        .await?;
    assert_eq!(ignored_close.status(), StatusCode::NO_CONTENT);
    assert!(!ignored_close.headers().contains_key("stream-closed"));
    Ok(())
}

#[test]
#[timeout("120s")]
async fn post_input_enforces_external_producer_sequence_and_epoch(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let session = Uuid::new_v4().to_string();
    let input = echo_stream_path(&session, "input");
    let url = agent.base_url.join(&input)?;
    let post = |epoch: &str, sequence: &str, value: &str| {
        agent
            .client
            .post(url.clone())
            .header(CONTENT_TYPE, "application/json")
            .header("producer-id", "producer")
            .header("producer-epoch", epoch)
            .header("producer-seq", sequence)
            .body(format!("\"{value}\""))
    };

    for (epoch, sequence) in [("-1", "0"), ("0", "1.0"), ("9007199254740992", "0")] {
        assert_eq!(
            post(epoch, sequence, "bad").send().await?.status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        agent
            .client
            .post(url.clone())
            .header("producer-id", "producer")
            .send()
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );

    let initial_gap = post("7", "1", "gap").send().await?;
    assert_eq!(initial_gap.status(), StatusCode::CONFLICT);
    assert_eq!(header(&initial_gap, "producer-expected-seq"), "0");
    assert_eq!(header(&initial_gap, "producer-received-seq"), "1");
    assert_invocation_receipt(agent, &initial_gap).await?;

    let first = post("7", "0", "zero").send().await?;
    assert_eq!(first.status(), StatusCode::OK);
    assert_no_invocation_receipt(&first);
    let first_offset = header(&first, "stream-next-offset");
    let second = post("7", "1", "one").send().await?;
    assert_eq!(second.status(), StatusCode::OK);
    assert_eq!(header(&second, "producer-seq"), "1");
    let duplicate = post("7", "0", "ignored").send().await?;
    assert_eq!(duplicate.status(), StatusCode::NO_CONTENT);
    assert_eq!(header(&duplicate, "stream-next-offset"), first_offset);
    assert_eq!(header(&duplicate, "producer-seq"), "1");

    let gap = post("7", "3", "gap").send().await?;
    assert_eq!(gap.status(), StatusCode::CONFLICT);
    assert_eq!(header(&gap, "producer-expected-seq"), "2");
    assert_eq!(header(&gap, "producer-received-seq"), "3");
    let fenced = post("6", "2", "fenced").send().await?;
    assert_eq!(fenced.status(), StatusCode::FORBIDDEN);
    assert_eq!(header(&fenced, "producer-epoch"), "7");

    let new_epoch = post("8", "0", "new-epoch").send().await?;
    assert_eq!(new_epoch.status(), StatusCode::OK);
    assert_eq!(header(&new_epoch, "producer-seq"), "0");

    let closed = post("8", "1", "closed")
        .header("stream-closed", "true")
        .send()
        .await?;
    assert_eq!(closed.status(), StatusCode::OK);
    let final_offset = header(&closed, "stream-next-offset");
    let retried = post("8", "1", "different")
        .header("stream-closed", "true")
        .send()
        .await?;
    assert_eq!(retried.status(), StatusCode::NO_CONTENT);
    assert_eq!(header(&retried, "producer-seq"), "1");
    assert_eq!(header(&retried, "stream-next-offset"), final_offset);

    let after_close = post("8", "2", "after-close").send().await?;
    assert_eq!(after_close.status(), StatusCode::CONFLICT);
    assert_eq!(header(&after_close, "stream-closed"), "true");
    assert_eq!(header(&after_close, "stream-next-offset"), final_offset);

    let output = echo_stream_path(&session, "output");
    wait_for_closed(agent, &output).await?;
    assert_eq!(
        agent
            .client
            .get(agent.base_url.join(&output)?)
            .send()
            .await?
            .json::<Value>()
            .await?,
        serde_json::json!(["zero", "one", "new-epoch", "closed"])
    );
    Ok(())
}

#[test]
#[timeout("180s")]
async fn post_input_offsets_and_retry_survive_reconstruction(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let session = Uuid::new_v4().to_string();
    let id = format!("ds3-{session}");
    let agent_id = agent
        .client
        .put(
            agent
                .base_url
                .join(&format!("/durable-stream-agents/{id}/agent-id"))?,
        )
        .send()
        .await?
        .json::<String>()
        .await?;
    let worker = OwnedAgentId::new(agent.env_id, &AgentId(Uuid::parse_str(&agent_id)?));
    assert_eq!(
        worker,
        derive_keyed_agent_id(
            &agent.user,
            &agent.component_id,
            &agent_key!("DurableStreamAgent", id.clone()),
        )
        .await?
    );
    let input = echo_stream_path(&session, "input");
    let output = echo_stream_path(&session, "output");
    let mut offsets = Vec::new();
    for sequence in 0..100 {
        let response = agent
            .client
            .post(agent.base_url.join(&input)?)
            .header(CONTENT_TYPE, "application/json")
            .header("producer-id", "sequential")
            .header("producer-epoch", "0")
            .header("producer-seq", sequence.to_string())
            .json(&format!("value-{sequence:03}"))
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "sequence {sequence}");
        offsets.push(header(&response, "stream-next-offset"));
    }
    assert!(offsets.windows(2).all(|pair| pair[0] < pair[1]));

    // The per-stream append budget is exactly 100 requests per one-second window.
    tokio::time::sleep(Duration::from_millis(1100)).await;

    agent.user.simulated_crash(&worker).await?;

    let retry = agent
        .client
        .post(agent.base_url.join(&input)?)
        .header(CONTENT_TYPE, "application/json")
        .header("producer-id", "sequential")
        .header("producer-epoch", "0")
        .header("producer-seq", "99")
        .header("stream-closed", "true")
        .json("value-099")
        .send()
        .await?;
    assert_eq!(retry.status(), StatusCode::NO_CONTENT);
    assert_eq!(header(&retry, "stream-next-offset"), offsets[99]);
    assert_eq!(header(&retry, "producer-seq"), "99");

    let close = agent
        .client
        .post(agent.base_url.join(&input)?)
        .header("stream-closed", "true")
        .send()
        .await?;
    assert_eq!(close.status(), StatusCode::NO_CONTENT);
    wait_for_closed(agent, &output).await?;
    let values = agent
        .client
        .get(agent.base_url.join(&output)?)
        .send()
        .await?
        .json::<Vec<String>>()
        .await?;
    assert_eq!(
        values,
        (0..100)
            .map(|i| format!("value-{i:03}"))
            .collect::<Vec<_>>()
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn lifecycle_json_binary_head_and_methods(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let session = Uuid::new_v4().to_string();
    let json = delayed_stream_path("json/3", &session, "$result", 0);

    let absent = agent
        .client
        .head(agent.base_url.join(&json)?)
        .send()
        .await?;
    assert_eq!(absent.status(), StatusCode::NOT_FOUND);

    let rejected = agent
        .client
        .put(agent.base_url.join(&json)?)
        .body("ignored input must not create a session")
        .send()
        .await?;
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    assert_no_invocation_receipt(&rejected);
    let mismatch = agent
        .client
        .put(agent.base_url.join(&json)?)
        .header(CONTENT_TYPE, "application/octet-stream")
        .send()
        .await?;
    assert_eq!(mismatch.status(), StatusCode::CONFLICT);
    assert_eq!(
        agent
            .client
            .head(agent.base_url.join(&json)?)
            .send()
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );

    let first = create(agent, &json).await?;
    assert_eq!(first.status(), StatusCode::CREATED);
    let receipt = assert_invocation_receipt(agent, &first).await?;
    assert_eq!(header(&first, CONTENT_TYPE.as_str()), "application/json");
    assert!(first.headers().contains_key("stream-next-offset"));
    let repeated = agent
        .client
        .put(agent.base_url.join(&json)?)
        .header("Idempotency-Key", "unrelated-external-key")
        .send()
        .await?;
    assert_eq!(repeated.status(), StatusCode::OK);
    assert_eq!(assert_invocation_receipt(agent, &repeated).await?, receipt);
    assert_eq!(
        agent
            .client
            .put(agent.base_url.join(&json)?)
            .body("must not be discarded on attach either")
            .send()
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );

    let head = agent
        .client
        .head(agent.base_url.join(&json)?)
        .send()
        .await?;
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(header(&head, CONTENT_TYPE.as_str()), "application/json");
    assert_eq!(header(&head, CACHE_CONTROL.as_str()), "no-store");
    assert_no_invocation_receipt(&head);
    assert!(head.bytes().await?.is_empty());

    wait_for_closed(agent, &json).await?;
    let get = agent.client.get(agent.base_url.join(&json)?).send().await?;
    assert_eq!(get.status(), StatusCode::OK);
    assert_eq!(
        get.json::<Value>().await?,
        serde_json::json!(["message-0000", "message-0001", "message-0002"])
    );

    let response = agent
        .client
        .post(agent.base_url.join(&json)?)
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(header(&response, ALLOW.as_str()), "PUT, HEAD, GET, DELETE");

    let session_path = format!("/durable-stream-agents/ds3-{session}/json/3/invocations/{session}");
    for _ in 0..2 {
        assert_eq!(
            agent
                .client
                .delete(agent.base_url.join(&session_path)?)
                .send()
                .await?
                .status(),
            StatusCode::NO_CONTENT
        );
    }
    let ended = agent.client.get(agent.base_url.join(&json)?).send().await?;
    assert_eq!(ended.status(), StatusCode::OK);
    assert_eq!(header(&ended, "stream-closed"), "true");
    assert!(!ended.headers().contains_key("stream-cancelled"));
    assert_eq!(
        ended.json::<Value>().await?,
        serde_json::json!(["message-0000", "message-0001", "message-0002"])
    );
    assert_eq!(
        agent
            .client
            .delete(agent.base_url.join(&json)?)
            .send()
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    for method in [
        Method::GET,
        Method::HEAD,
        Method::POST,
        Method::DELETE,
        Method::PUT,
    ] {
        let expected = if method == Method::PUT {
            StatusCode::CONFLICT
        } else {
            StatusCode::GONE
        };
        assert_eq!(
            agent
                .client
                .request(method, agent.base_url.join(&json)?)
                .send()
                .await?
                .status(),
            expected
        );
    }

    let bytes_session = Uuid::new_v4().to_string();
    let bytes_path = delayed_stream_path("bytes/260", &bytes_session, "$result", 0);
    assert_eq!(
        create(agent, &bytes_path).await?.status(),
        StatusCode::CREATED
    );
    let head = agent
        .client
        .head(agent.base_url.join(&bytes_path)?)
        .send()
        .await?;
    assert_eq!(
        header(&head, CONTENT_TYPE.as_str()),
        "application/octet-stream"
    );
    wait_for_closed(agent, &bytes_path).await?;
    let mut offset = "-1".to_owned();
    let mut bytes = Vec::new();
    loop {
        let response = agent
            .client
            .get(
                agent
                    .base_url
                    .join(&format!("{bytes_path}&offset={offset}"))?,
            )
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let done = response
            .headers()
            .get("stream-up-to-date")
            .is_some_and(|value| value == "true");
        let next = header(&response, "stream-next-offset");
        bytes.extend_from_slice(&response.bytes().await?);
        if done {
            break;
        }
        assert_ne!(
            next, offset,
            "catch-up must advance while more bytes remain"
        );
        offset = next;
    }
    assert_eq!(bytes, (0..260).map(|i| (i % 251) as u8).collect::<Vec<_>>());

    let echo_session = Uuid::new_v4().to_string();
    let echo_input = stream_path("echo", &echo_session, "input");
    assert_eq!(
        create(agent, &echo_input).await?.status(),
        StatusCode::CREATED
    );
    for slot in ["input", "output"] {
        let path = stream_path("echo", &echo_session, slot);
        let response = agent
            .client
            .head(agent.base_url.join(&path)?)
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(header(&response, CONTENT_TYPE.as_str()), "application/json");
    }
    Ok(())
}

#[test]
#[timeout("120s")]
async fn generated_session_location_and_manifest(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let base = format!("/durable-stream-agents/generated-{}/json/2", Uuid::new_v4());
    let created = create(agent, &format!("{base}?delay_ms=0")).await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let receipt = assert_invocation_receipt(agent, &created).await?;
    let location = header(&created, "location");
    let session = location
        .strip_prefix(&format!("{base}/invocations/"))
        .expect("Location must identify a session below the original method URL");
    assert!(!session.is_empty());
    assert!(!session.contains('/'));
    let stream = format!("{location}/streams/$result");
    wait_for_closed(agent, &stream).await?;

    let metadata = agent
        .client
        .get(agent.base_url.join(&location)?)
        .send()
        .await?;
    assert_eq!(metadata.status(), StatusCode::OK);
    assert_eq!(header(&metadata, "cache-control"), "no-store");
    assert_no_invocation_receipt(&metadata);
    let metadata = metadata.json::<Value>().await?;
    assert_eq!(metadata["session"], session);
    assert_eq!(metadata["closed"], true);
    let slots = metadata["streams"].as_array().unwrap();
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0]["name"], "$result");
    assert_eq!(slots[0]["contentType"], "application/json");
    assert_eq!(slots[0]["closed"], true);
    assert_eq!(slots[0]["cancelled"], false);

    let head = agent
        .client
        .head(agent.base_url.join(&location)?)
        .send()
        .await?;
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(header(&head, "content-type"), "application/json");
    assert_eq!(header(&head, "stream-closed"), "true");
    assert!(head.bytes().await?.is_empty());
    let replay = agent
        .client
        .put(agent.base_url.join(&format!("{location}?delay_ms=0"))?)
        .header("Idempotency-Key", "different-from-session-identity")
        .send()
        .await?;
    assert_eq!(replay.status(), StatusCode::OK);
    assert_eq!(assert_invocation_receipt(agent, &replay).await?, receipt);
    let conflict = create(agent, &format!("{location}?delay_ms=1")).await?;
    assert_eq!(conflict.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_no_invocation_receipt(&conflict);
    let data = agent
        .client
        .get(agent.base_url.join(&stream)?)
        .send()
        .await?;
    assert_eq!(data.status(), StatusCode::OK);
    assert_eq!(
        data.json::<Value>().await?,
        serde_json::json!(["message-0000", "message-0001"])
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn expiry_headers_are_validated_and_reported(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let zero_session = Uuid::new_v4().to_string();
    let zero_path = stream_path("echo", &zero_session, "input");
    let zero = agent
        .client
        .put(agent.base_url.join(&zero_path)?)
        .header("stream-ttl", "0")
        .send()
        .await?;
    assert_eq!(zero.status(), StatusCode::CREATED);
    assert_eq!(header(&zero, "stream-ttl"), "0");
    let expired = agent
        .client
        .head(agent.base_url.join(&zero_path)?)
        .send()
        .await?;
    assert_eq!(expired.status(), StatusCode::NOT_FOUND);
    assert_eq!(header(&expired, CACHE_CONTROL.as_str()), "no-store");

    let session = Uuid::new_v4().to_string();
    let path = stream_path("echo", &session, "input");
    let created = agent
        .client
        .put(agent.base_url.join(&path)?)
        .header("stream-ttl", "2")
        .send()
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    assert_eq!(header(&created, "stream-ttl"), "2");
    assert_eq!(header(&created, CACHE_CONTROL.as_str()), "no-store");

    let head = agent
        .client
        .head(agent.base_url.join(&path)?)
        .send()
        .await?;
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(header(&head, "stream-ttl"), "2");
    assert_eq!(header(&head, CACHE_CONTROL.as_str()), "no-store");
    assert_eq!(
        agent
            .client
            .put(agent.base_url.join(&path)?)
            .header("stream-ttl", "2")
            .send()
            .await?
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        agent
            .client
            .put(agent.base_url.join(&path)?)
            .send()
            .await?
            .status(),
        StatusCode::CONFLICT
    );

    for invalid in ["01", "-1", "+1", "1 0"] {
        let path = stream_path("echo", &Uuid::new_v4().to_string(), "input");
        assert_eq!(
            agent
                .client
                .put(agent.base_url.join(&path)?)
                .header("stream-ttl", invalid)
                .send()
                .await?
                .status(),
            StatusCode::BAD_REQUEST,
            "{invalid:?}"
        );
    }
    let path = stream_path("echo", &Uuid::new_v4().to_string(), "input");
    assert_eq!(
        agent
            .client
            .put(agent.base_url.join(&path)?)
            .header("stream-ttl", "1")
            .header("stream-expires-at", "2099-01-01T00:00:00Z")
            .send()
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    let absolute = "2099-01-01T00:00:00Z";
    let path = stream_path("echo", &Uuid::new_v4().to_string(), "input");
    let created = agent
        .client
        .put(agent.base_url.join(&path)?)
        .header("stream-expires-at", "2099-01-01T01:00:00+01:00")
        .send()
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    assert_eq!(header(&created, "stream-expires-at"), absolute);
    let path = stream_path("echo", &Uuid::new_v4().to_string(), "input");
    assert_eq!(
        agent
            .client
            .put(agent.base_url.join(&path)?)
            .header("stream-expires-at", "2000-01-01T00:00:00Z")
            .send()
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn scalar_argument_does_not_hide_named_output(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let session = Uuid::new_v4().to_string();
    let base = format!("/durable-stream-agents/ds3-{session}/shadow/payload/invocations/{session}");
    let path = format!("{base}/streams/output");
    assert_eq!(create(agent, &path).await?.status(), StatusCode::CREATED);
    wait_for_closed(agent, &path).await?;
    let data = agent.client.get(agent.base_url.join(&path)?).send().await?;
    assert_eq!(data.status(), StatusCode::OK);
    assert_eq!(data.json::<Value>().await?, serde_json::json!(["payload"]));
    let manifest = agent.client.get(agent.base_url.join(&base)?).send().await?;
    assert_eq!(manifest.status(), StatusCode::OK);
    let manifest = manifest.json::<Value>().await?;
    let slots = manifest["streams"].as_array().unwrap();
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0]["name"], "output");
    Ok(())
}

#[test]
#[timeout("120s")]
async fn phantom_and_ephemeral_sessions_have_stable_distinct_identities(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    for mode in ["phantom", "ephemeral"] {
        let session = Uuid::new_v4().to_string();
        let base = format!("/{mode}-stream-agents/identity/first");
        let path = format!("{base}/invocations/{session}/streams/$result");
        assert_eq!(
            create(agent, &path).await?.status(),
            StatusCode::CREATED,
            "{mode}"
        );
        wait_for_closed(agent, &path).await?;
        assert_eq!(create(agent, &path).await?.status(), StatusCode::OK);
        let mismatch =
            format!("/{mode}-stream-agents/identity/second/invocations/{session}/streams/$result");
        assert_eq!(
            create(agent, &mismatch).await?.status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let data = agent.client.get(agent.base_url.join(&path)?).send().await?;
        assert_eq!(data.status(), StatusCode::OK);
        let first = data.json::<Vec<String>>().await?;
        assert_eq!(first.len(), 2);
        assert_eq!(first[0], "first");

        let created = create(agent, &base).await?;
        assert_eq!(created.status(), StatusCode::CREATED);
        let generated = header(&created, "location");
        let generated_path = format!("{generated}/streams/$result");
        wait_for_closed(agent, &generated_path).await?;
        let data = agent
            .client
            .get(agent.base_url.join(&generated_path)?)
            .send()
            .await?;
        assert_eq!(data.status(), StatusCode::OK);
        let second = data.json::<Vec<String>>().await?;
        assert_eq!(second.len(), 2);
        assert_eq!(second[0], "first");
        assert_ne!(
            first[1], second[1],
            "different sessions must address distinct {mode} agents"
        );
    }
    Ok(())
}

#[test]
#[timeout("120s")]
async fn session_put_binds_body_query_header_and_path(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let session = Uuid::new_v4().to_string();
    let base =
        format!("/durable-stream-agents/ds3-{session}/bound/route-value/invocations/{session}");
    let session_url = agent.base_url.join(&format!("{base}?count=3"))?;
    let stream = format!("{base}/streams/$result?count=3");
    assert_eq!(
        create(agent, &stream).await?.status(),
        StatusCode::BAD_REQUEST
    );

    for request in [
        agent
            .client
            .put(agent.base_url.join(&format!("{base}?count=3&v=3"))?)
            .header("x-label", "header-value")
            .json(&serde_json::json!({"message": "body-value"})),
        agent
            .client
            .put(session_url.clone())
            .json(&serde_json::json!({"message": "body-value"})),
        agent
            .client
            .put(session_url.clone())
            .header("x-label", "header-value")
            .json(&serde_json::json!({"message": 42})),
        agent
            .client
            .put(session_url.clone())
            .header("x-label", "header-value")
            .json(&serde_json::json!("body-value")),
    ] {
        assert_eq!(request.send().await?.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            agent
                .client
                .head(session_url.clone())
                .send()
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
    }

    let mut receipt = None;
    for expected in [StatusCode::CREATED, StatusCode::OK] {
        let response = agent
            .client
            .put(session_url.clone())
            .header("x-label", "header-value")
            .json(&serde_json::json!({"message": "body-value"}))
            .send()
            .await?;
        assert_eq!(response.status(), expected);
        let current = assert_invocation_receipt(agent, &response).await?;
        if let Some(previous) = &receipt {
            assert_eq!(&current, previous);
        }
        receipt = Some(current);
    }
    for (label, message) in [
        ("different-header", "body-value"),
        ("header-value", "different-body"),
    ] {
        let response = agent
            .client
            .put(session_url.clone())
            .header("x-label", label)
            .json(&serde_json::json!({"message": message}))
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_no_invocation_receipt(&response);
    }

    for (method, path) in [
        (reqwest::Method::PUT, format!("{base}?count=3&v=3")),
        (reqwest::Method::HEAD, format!("{base}?v=3")),
        (reqwest::Method::DELETE, format!("{base}?v=3")),
        (
            reqwest::Method::GET,
            format!("{base}/streams/$result?offset=now&v=3"),
        ),
        (
            reqwest::Method::DELETE,
            format!("{base}/streams/$result?v=3"),
        ),
    ] {
        let response = agent
            .client
            .request(method, agent.base_url.join(&path)?)
            .header("x-label", "header-value")
            .json(&serde_json::json!({"message": "body-value"}))
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
    }

    let existing_slot = agent
        .client
        .put(agent.base_url.join(&stream)?)
        .header("Idempotency-Key", "unrelated-slot-key")
        .send()
        .await?;
    assert_eq!(existing_slot.status(), StatusCode::OK);
    assert_eq!(
        Some(assert_invocation_receipt(agent, &existing_slot).await?),
        receipt
    );
    wait_for_closed(agent, &stream).await?;
    let response = agent
        .client
        .get(agent.base_url.join(&stream)?)
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<Value>().await?,
        serde_json::json!([
            "route-value|header-value|0|body-value",
            "route-value|header-value|1|body-value",
            "route-value|header-value|2|body-value"
        ])
    );
    let read_without_arguments = agent
        .client
        .get(
            agent
                .base_url
                .join(&format!("{base}/streams/$result?offset=now"))?,
        )
        .send()
        .await?;
    assert_eq!(read_without_arguments.status(), StatusCode::OK);
    assert_eq!(
        read_without_arguments.json::<Value>().await?,
        serde_json::json!([])
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn session_conflicts_unknown_slots_and_offsets(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let session = Uuid::new_v4().to_string();
    let path = stream_path("isolated-a/2", &session, "$result");
    assert_eq!(create(agent, &path).await?.status(), StatusCode::CREATED);

    let changed_args = stream_path("isolated-a/3", &session, "$result");
    assert_eq!(
        create(agent, &changed_args).await?.status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let other_method = stream_path("isolated-b/2", &session, "$result");
    assert_eq!(
        create(agent, &other_method).await?.status(),
        StatusCode::CREATED
    );
    for (stream, expected) in [
        (&path, serde_json::json!(["a-0", "a-1"])),
        (&other_method, serde_json::json!(["b-0", "b-1"])),
    ] {
        wait_for_closed(agent, stream).await?;
        assert_eq!(create(agent, stream).await?.status(), StatusCode::OK);
        let response = agent
            .client
            .get(agent.base_url.join(stream)?)
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.json::<Value>().await?, expected);
    }

    let unknown = stream_path("isolated-a/2", &session, "missing");
    assert_eq!(
        agent
            .client
            .get(agent.base_url.join(&unknown)?)
            .send()
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    let fresh_unknown = stream_path("isolated-a/2", &Uuid::new_v4().to_string(), "missing");
    assert_eq!(
        agent
            .client
            .get(agent.base_url.join(&fresh_unknown)?)
            .send()
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );

    let malformed = format!("{path}?offset=not-an-offset");
    assert_eq!(
        agent
            .client
            .get(agent.base_url.join(&malformed)?)
            .send()
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    let now = format!("{path}?offset=now");
    let now_response = agent.client.get(agent.base_url.join(&now)?).send().await?;
    assert_eq!(now_response.status(), StatusCode::OK);
    assert_eq!(now_response.json::<Value>().await?, serde_json::json!([]));

    let beyond = format!("{path}?offset=0100000000000000ffffffffffffffff0000000000000000");
    let beyond = agent
        .client
        .get(agent.base_url.join(&beyond)?)
        .send()
        .await?;
    assert_eq!(beyond.status(), StatusCode::OK);
    assert_eq!(beyond.json::<Value>().await?, serde_json::json!([]));
    Ok(())
}

#[test]
#[timeout("120s")]
async fn websocket_and_http_sessions_have_isolated_identities(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    use crate::api::streaming_rpc::{
        connect_public_invocation_socket, receive_public_response, receive_public_stream_readiness,
        send_public_request,
    };
    use golem_common::model::invocation_session_public::{
        DecimalU64, INVOCATION_SESSION_VERSION, InvocationSelector, PublicClientMessage,
        PublicInvocationOutcome, PublicServerMessage, PublicStreamDirection, PublicStreamOutcome,
    };

    let session = Uuid::new_v4().to_string();
    let input_reference = Uuid::new_v4();
    let mut socket =
        connect_public_invocation_socket(&agent.user.deps, agent.env_id, Some(&agent.user.token))
            .await?;
    send_public_request(
        &mut socket,
        &PublicClientMessage::InvocationStart {
            attempt_id: Uuid::new_v4(),
            config: Vec::new(),
            idempotency_key: session.clone(),
            method_parameters: native_input_stream(input_reference).try_into()?,
            selector: Box::new(InvocationSelector {
                agent_type: "DurableStreamAgent".into(),
                application: agent.application_name.clone(),
                target: golem_common::model::invocation_session_public::PublicAgentTarget::Key {
                    constructor_parameters: native_constructor_id(format!("ds3-{session}")),
                },
                environment: agent.environment_name.clone(),
                method: "echo".into(),
            }),
            version: INVOCATION_SESSION_VERSION,
        },
    )
    .await?;
    let accepted = receive_public_stream_readiness(&mut socket).await?;
    let mappings = match accepted {
        PublicServerMessage::InvocationAccepted { mappings, .. }
        | PublicServerMessage::InvocationReady { mappings, .. } => mappings,
        other => anyhow::bail!("invocation was not accepted: {other:?}"),
    };
    let input_channel = mappings
        .iter()
        .find(|mapping| mapping.provisional_ref == Some(input_reference))
        .ok_or_else(|| anyhow::anyhow!("missing input mapping"))?
        .channel;
    send_public_request(
        &mut socket,
        &PublicClientMessage::InputStreamItem {
            channel: input_channel,
            sequence: DecimalU64(0),
            value: native_string("ws-first"),
            version: INVOCATION_SESSION_VERSION,
        },
    )
    .await?;
    let mut output = Vec::new();
    loop {
        if let PublicServerMessage::OutputStreamItem { value, .. } =
            receive_public_response(&mut socket).await?
        {
            output.push(value);
            break;
        }
    }
    let input_path = echo_stream_path(&session, "input");
    for method in [Method::GET, Method::HEAD, Method::DELETE] {
        let response = agent
            .client
            .request(method, agent.base_url.join(&input_path)?)
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    // The HTTP session is a second invocation of the same agent, so it stays queued while the
    // websocket invocation runs, and its append is acknowledged only after it becomes ready.
    let http_append = append_json(agent, &input_path, serde_json::json!("http-only"), true);
    let websocket = async {
        send_public_request(
            &mut socket,
            &PublicClientMessage::InputStreamItem {
                channel: input_channel,
                sequence: DecimalU64(1),
                value: native_string("ws-last"),
                version: INVOCATION_SESSION_VERSION,
            },
        )
        .await?;
        send_public_request(
            &mut socket,
            &PublicClientMessage::StreamEnd {
                channel: input_channel,
                direction: PublicStreamDirection::Input,
                outcome: PublicStreamOutcome::Finished,
                sequence: DecimalU64(2),
                version: INVOCATION_SESSION_VERSION,
            },
        )
        .await?;
        loop {
            match receive_public_response(&mut socket).await? {
                PublicServerMessage::OutputStreamItem { value, .. } => output.push(value),
                PublicServerMessage::InvocationFinished { outcome, .. } => {
                    assert!(matches!(outcome, PublicInvocationOutcome::Success));
                    break;
                }
                PublicServerMessage::InvocationRejected { code, message, .. } => {
                    anyhow::bail!("invocation rejected ({code:?}): {message}");
                }
                _ => {}
            }
        }
        anyhow::Ok(())
    };
    let (http_append, ()) = tokio::try_join!(http_append, websocket)?;
    assert_eq!(http_append.status(), StatusCode::NO_CONTENT);
    let public_values = serde_json::json!([native_string("ws-first"), native_string("ws-last")]);
    assert_eq!(serde_json::json!(output), public_values);
    let values = serde_json::json!(["http-only"]);
    for slot in ["input", "output"] {
        let path = stream_path("echo", &session, slot);
        wait_for_closed(agent, &path).await?;
        let head = agent
            .client
            .head(agent.base_url.join(&path)?)
            .send()
            .await?;
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(header(&head, "content-type"), "application/json");
        let response = agent.client.get(agent.base_url.join(&path)?).send().await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(header(&response, "stream-closed"), "true");
        assert_eq!(response.json::<Value>().await?, values);
    }
    Ok(())
}

#[test]
#[timeout("180s")]
async fn session_delete_is_cooperative_and_survives_reconstruction(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    use golem_common::model::durable_stream::{
        StreamError, StreamTerminal, StreamTerminalAuthor, StreamTerminalOrigin,
    };

    let session = Uuid::new_v4().to_string();
    let id = format!("ds3-{session}");
    let path = delayed_stream_path("cancellation-output/5", &session, "$result", 5000);
    let session_path = format!(
        "/durable-stream-agents/{id}/cancellation-output/5/invocations/{session}?delay_ms=5000"
    );
    assert_eq!(create(agent, &path).await?.status(), StatusCode::CREATED);

    let first = loop {
        let response = agent.client.get(agent.base_url.join(&path)?).send().await?;
        if response.content_length() != Some(2) {
            break response;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(
        first.json::<Value>().await?,
        serde_json::json!(["cancel-0"])
    );
    for _ in 0..2 {
        assert_eq!(
            agent
                .client
                .delete(agent.base_url.join(&session_path)?)
                .send()
                .await?
                .status(),
            StatusCode::NO_CONTENT
        );
    }
    wait_for_observations(agent, &id, &[0, 0, 1, 1, 1, 0, 0]).await?;
    let history = agent.client.get(agent.base_url.join(&path)?).send().await?;
    assert_eq!(history.status(), StatusCode::OK);
    assert_eq!(header(&history, "stream-closed"), "true");
    assert_eq!(header(&history, "stream-cancelled"), "true");
    assert_eq!(
        history.json::<Value>().await?,
        serde_json::json!(["cancel-0"])
    );

    let marked = agent
        .client
        .put(
            agent
                .base_url
                .join(&format!("/durable-stream-agents/{id}/mark/37"))?,
        )
        .send()
        .await?;
    assert_eq!(marked.status(), StatusCode::OK);
    assert_eq!(marked.json::<Value>().await?, serde_json::json!("37"));
    assert_eq!(observations(agent, &id).await?, vec![0, 0, 1, 1, 1, 37, 0]);

    let agent_id = agent
        .client
        .put(
            agent
                .base_url
                .join(&format!("/durable-stream-agents/{id}/agent-id"))?,
        )
        .send()
        .await?
        .json::<String>()
        .await?;
    let worker = OwnedAgentId::new(agent.env_id, &AgentId(Uuid::parse_str(&agent_id)?));
    assert_eq!(
        worker,
        derive_keyed_agent_id(
            &agent.user,
            &agent.component_id,
            &agent_key!("DurableStreamAgent", id.clone()),
        )
        .await?
    );
    let before = stream_terminals(agent.user.get_oplog(&worker, OplogIndex::INITIAL).await?)?;
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].1.authored_by, StreamTerminalAuthor::Host);
    assert_eq!(before[0].1.origin, StreamTerminalOrigin::Control);
    assert_eq!(
        before[0].1.terminal,
        StreamTerminal::Failed(StreamError::Interrupted("session deleted".into()))
    );
    agent.user.simulated_crash(&worker).await?;
    agent.user.resume(&worker, false).await?;
    assert_eq!(observations(agent, &id).await?, vec![0, 0, 1, 1, 1, 37, 0]);
    let history = agent.client.get(agent.base_url.join(&path)?).send().await?;
    assert_eq!(history.status(), StatusCode::OK);
    assert_eq!(header(&history, "stream-cancelled"), "true");
    assert_eq!(
        history.json::<Value>().await?,
        serde_json::json!(["cancel-0"])
    );
    assert_eq!(
        stream_terminals(agent.user.get_oplog(&worker, OplogIndex::INITIAL).await?)?,
        before,
        "administrative deletion must preserve Interrupted, not invent invocation cancellation"
    );
    Ok(())
}

#[test]
#[timeout("180s")]
async fn input_slot_delete_is_guest_observable_and_tombstoned(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let session = Uuid::new_v4().to_string();
    let id = format!("ds3-{session}");
    let input = stream_path("echo", &session, "input");
    let output = stream_path("echo", &session, "output");
    assert_eq!(create(agent, &input).await?.status(), StatusCode::CREATED);
    assert_eq!(
        append_json(agent, &input, serde_json::json!("kept"), false)
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let response = agent
                .client
                .get(agent.base_url.join(&output)?)
                .send()
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let values = response.json::<Value>().await?;
            if values != serde_json::json!([]) {
                assert_eq!(values, serde_json::json!(["kept"]));
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    assert_eq!(
        agent
            .client
            .delete(agent.base_url.join(&input)?)
            .send()
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    for method in [
        Method::GET,
        Method::HEAD,
        Method::POST,
        Method::DELETE,
        Method::PUT,
    ] {
        let expected = if method == Method::PUT {
            StatusCode::CONFLICT
        } else {
            StatusCode::GONE
        };
        assert_eq!(
            agent
                .client
                .request(method, agent.base_url.join(&input)?)
                .send()
                .await?
                .status(),
            expected
        );
    }
    use golem_common::model::durable_stream::{StreamError, StreamSessionRecord, StreamTerminal};

    let worker = derive_keyed_agent_id(
        &agent.user,
        &agent.component_id,
        &agent_key!("DurableStreamAgent", id.clone()),
    )
    .await?;
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let history = agent.user.get_oplog(&worker, OplogIndex::INITIAL).await?;
            let mut observed = Vec::new();
            for entry in history {
                if let PublicOplogEntry::StreamSession(params) = entry.entry {
                    let record = StreamSessionRecord::from_value(params.record.value())
                        .map_err(anyhow::Error::msg)?;
                    if let StreamSessionRecord::ConsumerTerminal(record) = record {
                        observed.push(record.terminal);
                    }
                }
            }
            if !observed.is_empty() {
                assert_eq!(
                    observed,
                    vec![StreamTerminal::Failed(StreamError::Interrupted(
                        "stream slot deleted".to_string(),
                    ))]
                );
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    Ok(())
}

#[test]
#[timeout("180s")]
async fn output_slot_delete_is_guest_observable_and_tombstoned(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let session = Uuid::new_v4().to_string();
    let id = format!("ds3-{session}");
    let output = delayed_stream_path("cancellation-output/5", &session, "$result", 5000);
    assert_eq!(create(agent, &output).await?.status(), StatusCode::CREATED);
    let first = loop {
        let response = agent
            .client
            .get(agent.base_url.join(&output)?)
            .send()
            .await?;
        if response.content_length() != Some(2) {
            break response;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(
        first.json::<Value>().await?,
        serde_json::json!(["cancel-0"])
    );
    assert_eq!(
        agent
            .client
            .delete(agent.base_url.join(&output)?)
            .send()
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    for method in [
        Method::GET,
        Method::HEAD,
        Method::POST,
        Method::DELETE,
        Method::PUT,
    ] {
        let expected = if method == Method::PUT {
            StatusCode::CONFLICT
        } else {
            StatusCode::GONE
        };
        assert_eq!(
            agent
                .client
                .request(method, agent.base_url.join(&output)?)
                .send()
                .await?
                .status(),
            expected
        );
    }
    wait_for_observations(agent, &id, &[0, 0, 1, 1, 1, 0, 0]).await?;

    let agent_id = agent
        .client
        .put(
            agent
                .base_url
                .join(&format!("/durable-stream-agents/{id}/agent-id"))?,
        )
        .send()
        .await?
        .json::<String>()
        .await?;
    let worker = OwnedAgentId::new(agent.env_id, &AgentId(Uuid::parse_str(&agent_id)?));
    assert_eq!(
        worker,
        derive_keyed_agent_id(
            &agent.user,
            &agent.component_id,
            &agent_key!("DurableStreamAgent", id.clone()),
        )
        .await?
    );
    agent.user.simulated_crash(&worker).await?;
    agent.user.resume(&worker, false).await?;
    for method in [Method::GET, Method::HEAD, Method::POST, Method::DELETE] {
        assert_eq!(
            agent
                .client
                .request(method, agent.base_url.join(&output)?)
                .send()
                .await?
                .status(),
            StatusCode::GONE
        );
    }
    assert_eq!(observations(agent, &id).await?, vec![0, 0, 1, 1, 1, 0, 0]);
    Ok(())
}

#[test]
#[tag(gol_102)]
#[timeout("120s")]
async fn live_reader_limit_and_disconnect_release(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let session = Uuid::new_v4().to_string();
    let path = stream_path("echo", &session, "input");
    assert_eq!(create(agent, &path).await?.status(), StatusCode::CREATED);
    let url = agent
        .base_url
        .join(&format!("{path}?offset=now&live=sse"))?;
    let mut readers = Vec::new();
    for _ in 0..15 {
        let mut response = agent.client.get(url.clone()).send().await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.chunk().await?.is_some());
        readers.push(response);
    }
    let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", url.port().unwrap())).await?;
    socket
        .write_all(
            format!(
                "GET {}?{} HTTP/1.1\r\nHost: {}\r\n\r\n",
                url.path(),
                url.query().unwrap(),
                agent.host_header.to_str()?
            )
            .as_bytes(),
        )
        .await?;
    let mut initial = Vec::new();
    while !initial.windows(2).any(|bytes| bytes == b"\n\n") {
        assert_ne!(socket.read_buf(&mut initial).await?, 0);
    }
    assert!(initial.starts_with(b"HTTP/1.1 200"));
    let rejected = agent.client.get(url.clone()).send().await?;
    assert_eq!(rejected.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(header(&rejected, "retry-after"), "1");
    socket.shutdown().await?;
    drop(socket);
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let response = agent.client.get(url.clone()).send().await?;
            if response.status() == StatusCode::OK {
                readers.push(response);
                break;
            }
            assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    let rejected = agent.client.get(url).send().await?;
    assert_eq!(rejected.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(header(&rejected, "retry-after"), "1");
    Ok(())
}

#[test]
#[timeout("120s")]
async fn catch_up_burst_is_rate_limited_and_recovers(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let session = Uuid::new_v4().to_string();
    let path = delayed_stream_path("json/1", &session, "$result", 0);
    assert_eq!(create(agent, &path).await?.status(), StatusCode::CREATED);
    wait_for_closed(agent, &path).await?;
    let url = agent.base_url.join(&path)?;
    let responses =
        futures::future::join_all((0..256).map(|_| agent.client.get(url.clone()).send())).await;
    let mut rejected = 0;
    let mut accepted = 0;
    for response in responses {
        let response = response?;
        if response.status() == StatusCode::TOO_MANY_REQUESTS {
            rejected += 1;
        } else {
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.json::<Value>().await?,
                serde_json::json!(["message-0000"])
            );
            accepted += 1;
        }
    }
    assert!(accepted > 0);
    assert!(rejected > 0, "catch-up burst never reached the rate limit");
    tokio::time::sleep(Duration::from_secs(1)).await;
    let recovered = agent.client.get(url).send().await?;
    assert_eq!(recovered.status(), StatusCode::OK);
    assert_eq!(
        recovered.json::<Value>().await?,
        serde_json::json!(["message-0000"])
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn long_poll_wakes_and_times_out(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let session = Uuid::new_v4().to_string();
    let path = delayed_stream_path("json/2", &session, "$result", 300);
    assert_eq!(create(agent, &path).await?.status(), StatusCode::CREATED);

    let started = Instant::now();
    let wake = agent
        .client
        .get(
            agent
                .base_url
                .join(&format!("{path}&offset=now&live=long-poll"))?,
        )
        .send()
        .await?;
    assert_eq!(wake.status(), StatusCode::OK);
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(!wake.json::<Value>().await?.as_array().unwrap().is_empty());

    let timeout_session = Uuid::new_v4().to_string();
    let timeout_path = stream_path("echo", &timeout_session, "input");
    assert_eq!(
        create(agent, &timeout_path).await?.status(),
        StatusCode::CREATED
    );
    let head = agent
        .client
        .head(agent.base_url.join(&timeout_path)?)
        .send()
        .await?;
    let offset = header(&head, "stream-next-offset");
    let started = Instant::now();
    let response = agent
        .client
        .get(
            agent
                .base_url
                .join(&format!("{timeout_path}?offset={offset}&live=long-poll"))?,
        )
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(started.elapsed() >= Duration::from_secs(29));
    assert_eq!(header(&response, "stream-next-offset"), offset);
    assert!(response.headers().contains_key("stream-cursor"));
    assert_eq!(header(&response, CACHE_CONTROL.as_str()), "no-store");
    Ok(())
}

#[test]
#[timeout("180s")]
async fn output_stream_survives_guest_sleep_suspension(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let session = Uuid::new_v4().to_string();
    let path = delayed_stream_path("json/1", &session, "$result", 15000);
    assert_eq!(create(agent, &path).await?.status(), StatusCode::CREATED);
    wait_for_closed(agent, &path).await?;
    let result = agent.client.get(agent.base_url.join(&path)?).send().await?;
    assert_eq!(result.status(), StatusCode::OK);
    assert_eq!(header(&result, "stream-closed"), "true");
    assert!(!result.headers().contains_key("stream-cancelled"));
    assert_eq!(
        result.json::<Value>().await?,
        serde_json::json!(["message-0000"])
    );
    Ok(())
}

#[test]
#[timeout("180s")]
async fn trapped_output_closes_without_the_cancelled_header(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    use golem_common::model::durable_stream::{
        LocalStreamId, SessionStreamRole, StreamError, StreamRegisteredRecord, StreamTerminal,
        StreamTerminalAuthor, StreamTerminalOrigin,
    };

    let session = Uuid::new_v4().to_string();
    let path = stream_path("trapped-output", &session, "$result");
    assert_eq!(create(agent, &path).await?.status(), StatusCode::CREATED);
    let prefix = agent
        .client
        .get(agent.base_url.join(&format!("{path}?live=long-poll"))?)
        .send()
        .await?;
    assert_eq!(prefix.status(), StatusCode::OK);
    assert_eq!(
        prefix.json::<Value>().await?,
        serde_json::json!(["before-trap"])
    );
    let input = stream_path("trapped-output", &session, "input");
    assert_eq!(
        append_json(agent, &input, serde_json::json!("trap"), true)
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    wait_for_closed(agent, &path).await?;
    let worker = derive_keyed_agent_id(
        &agent.user,
        &agent.component_id,
        &agent_key!("DurableStreamAgent", format!("ds3-{session}")),
    )
    .await?;
    let history = agent.user.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let output = history
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::StreamRegistered(params) => {
                let record = StreamRegisteredRecord::from_value(params.record.value()).unwrap();
                (record.session_role == Some(SessionStreamRole::Output))
                    .then_some(LocalStreamId(entry.oplog_index))
            }
            _ => None,
        })
        .expect("registered output");
    let before = stream_terminals(history)?;
    let selected = before
        .iter()
        .filter(|(_, terminal)| terminal.stream_id == output)
        .collect::<Vec<_>>();
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].1.authored_by, StreamTerminalAuthor::Host);
    assert_eq!(selected[0].1.origin, StreamTerminalOrigin::Control);
    assert!(
        matches!(
            &selected[0].1.terminal,
            StreamTerminal::Failed(StreamError::Trapped(message))
                if message.contains("::trapped_output")
                    && message.contains("wasm `unreachable` instruction executed")
        ),
        "the selected output terminal: {:?}",
        selected[0].1
    );

    for recovered in [false, true] {
        if recovered {
            agent.user.simulated_crash(&worker).await?;
        }
        for method in [Method::GET, Method::HEAD] {
            let response = agent
                .client
                .request(method.clone(), agent.base_url.join(&path)?)
                .send()
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(header(&response, "stream-closed"), "true");
            assert!(
                !response.headers().contains_key("stream-cancelled"),
                "a producer trap is not consumer cancellation (recovered={recovered})"
            );
            if method == Method::GET {
                assert_eq!(
                    response.json::<Value>().await?,
                    serde_json::json!(["before-trap"])
                );
            }
        }
    }
    assert_eq!(
        stream_terminals(agent.user.get_oplog(&worker, OplogIndex::INITIAL).await?)?,
        before,
        "reading the failed output after crash must not replace or repeat its terminal"
    );
    Ok(())
}

#[test]
#[timeout("180s")]
async fn cancellation_closes_pending_output_without_waiting_for_guest(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let session = Uuid::new_v4().to_string();
    let session_path =
        format!("/durable-stream-agents/ds3-{session}/gated-output/invocations/{session}");
    assert_eq!(
        agent
            .client
            .delete(agent.base_url.join(&session_path)?)
            .send()
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    let gated = start_gated_output(agent, &session).await?;
    let head = agent
        .client
        .head(agent.base_url.join(&gated.path)?)
        .send()
        .await?;
    assert_eq!(head.status(), StatusCode::OK);
    assert!(!head.headers().contains_key("stream-closed"));
    let wrong_method = format!("/durable-stream-agents/ds3-{session}/json/1/invocations/{session}");
    assert_eq!(
        agent
            .client
            .delete(agent.base_url.join(&wrong_method)?)
            .send()
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        agent
            .client
            .delete(agent.base_url.join(&session_path)?)
            .send()
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_cancelled_output(agent, &gated.path).await?;

    agent
        .user
        .complete_promise(&agent.env_id, &gated.release, Vec::new())
        .await?;
    // This method runs after the gated invocation settles. Its marker proves the guest
    // returned its late output, rather than cancellation withdrawing an unstarted call.
    assert_eq!(
        observations(agent, &format!("ds3-{session}")).await?,
        vec![0, 0, 0, 0, 0, 1, 0]
    );
    assert_cancelled_output(agent, &gated.path).await?;
    agent.user.simulated_crash(&gated.worker).await?;
    assert_cancelled_output(agent, &gated.path).await?;
    Ok(())
}

#[test]
#[timeout("180s")]
async fn cancellation_closes_queued_output_without_starting_the_guest(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let session = Uuid::new_v4().to_string();
    let gated = start_gated_output(agent, &session).await?;
    let queued_session = Uuid::new_v4().to_string();
    let session_path =
        format!("/durable-stream-agents/ds3-{session}/json/1/invocations/{queued_session}");
    let path = format!("{session_path}/streams/$result?delay_ms=0");
    let created = create(agent, &path).await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let queued = assert_invocation_receipt(agent, &created).await?;
    assert_eq!(
        agent
            .client
            .delete(agent.base_url.join(&session_path)?)
            .send()
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_cancelled_output(agent, &path).await?;

    // The earlier invocation is still gated during reconstruction. The cancelled call
    // must remain readable without either preparation or guest execution.
    agent.user.simulated_crash(&gated.worker).await?;
    assert_cancelled_output(agent, &path).await?;
    agent
        .user
        .complete_promise(&agent.env_id, &gated.release, Vec::new())
        .await?;
    assert_eq!(
        observations(agent, &format!("ds3-{session}")).await?,
        vec![0, 0, 0, 0, 0, 1, 0]
    );
    let history = agent
        .user
        .get_oplog(&gated.worker, OplogIndex::INITIAL)
        .await?;
    assert!(
        !history.iter().any(|entry| matches!(
            &entry.entry,
            PublicOplogEntry::AgentInvocationStarted(start)
                if matches!(&start.invocation,
                    PublicAgentInvocation::AgentMethodInvocation(method)
                        if method.invocation_id == queued.id())
        )),
        "the cancelled queued invocation must never start"
    );
    assert_cancelled_output(agent, &path).await?;
    Ok(())
}

struct GatedOutput {
    worker: OwnedAgentId,
    release: PromiseId,
    path: String,
}

async fn start_gated_output(agent: &HttpTestContext, session: &str) -> anyhow::Result<GatedOutput> {
    let id = format!("ds3-{session}");
    let gate = agent
        .client
        .put(
            agent
                .base_url
                .join(&format!("/durable-stream-agents/{id}/create-output-gate"))?,
        )
        .send()
        .await?;
    assert_eq!(gate.status(), StatusCode::OK);
    let promise_index = gate.json::<String>().await?.parse::<u64>()?;
    let worker = derive_keyed_agent_id(
        &agent.user,
        &agent.component_id,
        &agent_key!("DurableStreamAgent", id),
    )
    .await?;
    let release = agent
        .user
        .promise_id(&worker, OplogIndex::from_u64(promise_index))
        .await?;
    let path = stream_path("gated-output", session, "$result");
    assert_eq!(create(agent, &path).await?.status(), StatusCode::CREATED);
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let history = agent.user.get_oplog(&worker, OplogIndex::INITIAL).await?;
            if history.iter().any(|entry| {
                matches!(
                    &entry.entry,
                    PublicOplogEntry::AgentInvocationStarted(start)
                        if matches!(&start.invocation,
                            PublicAgentInvocation::AgentMethodInvocation(method)
                                if method.method_name == "gated_output")
                )
            }) {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    Ok(GatedOutput {
        worker,
        release,
        path,
    })
}

async fn assert_cancelled_output(agent: &HttpTestContext, path: &str) -> anyhow::Result<()> {
    let mut long_poll = agent.base_url.join(path)?;
    long_poll.query_pairs_mut().append_pair("live", "long-poll");
    let result = agent
        .client
        .get(long_poll)
        .timeout(Duration::from_secs(3))
        .send()
        .await?;
    assert_eq!(result.status(), StatusCode::NO_CONTENT);
    assert_eq!(header(&result, "stream-closed"), "true");
    assert_eq!(header(&result, "stream-cancelled"), "true");
    for method in [Method::HEAD, Method::GET] {
        let result = agent
            .client
            .request(method.clone(), agent.base_url.join(path)?)
            .send()
            .await?;
        assert_eq!(result.status(), StatusCode::OK);
        assert_eq!(header(&result, "stream-closed"), "true");
        assert_eq!(header(&result, "stream-cancelled"), "true");
        if method == Method::GET {
            assert_eq!(result.json::<Value>().await?, serde_json::json!([]));
        }
    }
    Ok(())
}

#[test]
#[timeout("180s")]
async fn pending_output_and_data_share_long_poll_wait_budget(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let session = Uuid::new_v4().to_string();
    let path = delayed_stream_path("delayed-output/10000", &session, "$result", 60000);
    assert_eq!(create(agent, &path).await?.status(), StatusCode::CREATED);
    let started = Instant::now();
    let result = agent
        .client
        .get(agent.base_url.join(&format!("{path}&live=long-poll"))?)
        .send()
        .await?;
    assert_eq!(result.status(), StatusCode::NO_CONTENT);
    assert!(started.elapsed() >= Duration::from_secs(29));
    assert!(
        started.elapsed() < Duration::from_secs(36),
        "waiting for an output handle must not start a second 30s data wait: {:?}",
        started.elapsed()
    );
    assert!(!result.headers().contains_key("stream-closed"));
    assert_eq!(header(&result, "stream-up-to-date"), "true");
    Ok(())
}

#[test]
#[timeout("180s")]
async fn sse_reconnect_etag_and_binary_encoding(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let session = Uuid::new_v4().to_string();
    let path = delayed_stream_path("json/1000", &session, "$result", 1);
    assert_eq!(create(agent, &path).await?.status(), StatusCode::CREATED);
    let mut first = agent
        .client
        .get(agent.base_url.join(&format!("{path}&live=sse"))?)
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .send()
        .await?;
    assert_eq!(header(&first, CONTENT_TYPE.as_str()), "text/event-stream");
    assert_eq!(header(&first, CACHE_CONTROL.as_str()), "no-store");
    let disconnect_after = 100 + (Uuid::new_v4().as_u128() % 700) as usize;
    let mut messages = Vec::<String>::new();
    let mut pending = Vec::new();
    let resume_offset = 'read: loop {
        let chunk = first
            .chunk()
            .await?
            .ok_or_else(|| anyhow::anyhow!("SSE ended before the selected reconnect point"))?;
        pending.extend_from_slice(&chunk);
        while let Some(end) = pending.windows(2).position(|bytes| bytes == b"\n\n") {
            let event = String::from_utf8(pending.drain(..end + 2).collect())?;
            if let Some(data) = event.strip_prefix("event: data\ndata: ") {
                messages.extend(serde_json::from_str::<Vec<String>>(data.trim_end())?);
            } else if let Some(data) = event.strip_prefix("event: control\ndata: ") {
                let control: Value = serde_json::from_str(data.trim_end())?;
                if messages.len() >= disconnect_after {
                    assert!(
                        messages.len() < 1000,
                        "must reconnect before consuming the entire stream"
                    );
                    break 'read control["streamNextOffset"]
                        .as_str()
                        .expect("control offset")
                        .to_owned();
                }
            }
        }
    };
    drop(first);
    let resumed = agent
        .client
        .get(
            agent
                .base_url
                .join(&format!("{path}&live=sse&offset={resume_offset}"))?,
        )
        .send()
        .await?
        .text()
        .await?;
    let (remaining, final_offset) = parse_sse(&resumed)?;
    messages.extend(remaining);
    assert_eq!(
        messages,
        (0..1000)
            .map(|i| format!("message-{i:04}"))
            .collect::<Vec<_>>()
    );

    let reconnect = agent
        .client
        .get(
            agent
                .base_url
                .join(&format!("{path}&live=sse&offset={final_offset}"))?,
        )
        .send()
        .await?
        .text()
        .await?;
    assert!(
        parse_sse(&reconnect)?.0.is_empty(),
        "reconnect at the terminal offset duplicated data"
    );

    let catch_up = agent.client.get(agent.base_url.join(&path)?).send().await?;
    assert!(!catch_up.headers().contains_key("stream-closed"));
    assert_eq!(
        header(&catch_up, CACHE_CONTROL.as_str()),
        "public, max-age=31536000, immutable"
    );
    let etag = header(&catch_up, ETAG.as_str());
    let conditional = agent
        .client
        .get(agent.base_url.join(&path)?)
        .header(IF_NONE_MATCH, etag)
        .send()
        .await?;
    assert_eq!(conditional.status(), StatusCode::NOT_MODIFIED);
    assert!(conditional.bytes().await?.is_empty());

    let binary_session = Uuid::new_v4().to_string();
    let binary = delayed_stream_path("bytes/8", &binary_session, "$result", 0);
    assert_eq!(create(agent, &binary).await?.status(), StatusCode::CREATED);
    let response = agent
        .client
        .get(agent.base_url.join(&format!("{binary}&live=sse"))?)
        .send()
        .await?;
    assert_eq!(header(&response, "stream-sse-data-encoding"), "base64");
    let body = response.text().await?;
    let encoded = sse_data_events(&body)
        .next()
        .expect("binary SSE data event");
    assert_eq!(
        base64::engine::general_purpose::STANDARD.decode(encoded)?,
        (0..8).collect::<Vec<u8>>()
    );
    Ok(())
}

fn sse_data_events(body: &str) -> impl Iterator<Item = &str> {
    body.split("\n\n")
        .filter_map(|event| event.strip_prefix("event: data\ndata: ").map(str::trim_end))
}

fn parse_sse(body: &str) -> anyhow::Result<(Vec<String>, String)> {
    let mut messages = Vec::new();
    let mut offset = None;
    for event in body.split("\n\n") {
        if let Some(data) = event.strip_prefix("event: data\ndata: ") {
            messages.extend(serde_json::from_str::<Vec<String>>(data.trim_end())?);
        } else if let Some(data) = event.strip_prefix("event: control\ndata: ") {
            let control: Value = serde_json::from_str(data.trim_end())?;
            offset = control["streamNextOffset"].as_str().map(ToOwned::to_owned);
        }
    }
    Ok((
        messages,
        offset.ok_or_else(|| anyhow::anyhow!("SSE control event missing offset"))?,
    ))
}
