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

//! `sse` routes over a real HTTP connection: start, resume, end, failure and unknown event IDs.
//! The executor-kill row is in the `fault-matrix` suite, which owns its processes.

use super::stream_requests::header;
use super::{assert_invocation_receipt, assert_no_invocation_receipt};
use crate::custom_api::http_test_context::{HttpTestContext, per_database_test_context};
use golem_test_framework::config::EnvBasedTestDependencies;
use golem_test_framework::config::dsl_impl::fixture_agent_secret_defaults;
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use integration_tests::sse::{SseEvent, SseReader};
use pretty_assertions::assert_eq;
use reqwest::header::{CACHE_CONTROL, CONTENT_TYPE};
use reqwest::{Response, StatusCode};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::time::{Duration, Instant};
use test_r::{define_matrix_dimension, inherit_test_dep, test, timeout};
use uuid::Uuid;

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
    HttpTestContext::builder("golem_it_agent_sdk_rust_release", "golem-it:agent-sdk-rust")
        .agents(["DurableStreamAgent"])
        .build(deps)
        .await
        .unwrap()
}

per_database_test_context!(HttpTestContext, build_test_context);

define_matrix_dimension!(db: HttpTestContext -> "postgres", "sqlite");

/// The `sse` routes of one new agent.
struct SseAgent<'a> {
    http: &'a HttpTestContext,
    root: String,
}

impl<'a> SseAgent<'a> {
    fn new(http: &'a HttpTestContext) -> Self {
        Self {
            http,
            root: format!("/durable-stream-agents/sse-{}", Uuid::new_v4()),
        }
    }

    async fn start(&self, route: &str) -> anyhow::Result<Response> {
        let path = format!("{}/{route}", self.root);
        Ok(self.http.get(&path).send().await?)
    }

    async fn resume(&self, route: &str, event_id: &str) -> anyhow::Result<Response> {
        let path = format!("{}/{route}", self.root);
        let request = self.http.get(&path).header("Last-Event-ID", event_id);
        Ok(request.send().await?)
    }

    async fn invocations(&self) -> anyhow::Result<u64> {
        let response = self.start("sse-invocations").await?;
        assert_eq!(response.status(), StatusCode::OK);
        // Public JSON carries a 64-bit integer as a string.
        Ok(response.json::<String>().await?.parse()?)
    }
}

fn id(event: &SseEvent) -> &str {
    event.id.as_deref().expect("every event has an ID")
}

fn items(events: &[SseEvent]) -> anyhow::Result<Vec<Value>> {
    events
        .iter()
        .filter(|event| event.name.is_none() && event.data.is_some())
        .map(SseEvent::json)
        .collect()
}

fn expected_items(range: std::ops::RangeInclusive<u32>) -> Vec<Value> {
    range.map(|i| json!(format!("item-{i}"))).collect()
}

/// The end event of `sse_report` with `count` items.
fn report_end(count: u32) -> Value {
    json!({
        "outcome": {"kind": "completed"},
        "result": {"model": "reporter", "count": count}
    })
}

fn assert_ends_with(events: &[SseEvent], name: &str, data: Value) -> anyhow::Result<()> {
    let last = events.last().expect("the stream has events");
    assert_eq!(last.name.as_deref(), Some(name));
    assert_eq!(last.json()?, data);
    assert_eq!(events.iter().filter(|e| e.name.is_some()).count(), 1);
    Ok(())
}

/// The status, the headers except `date`, and the body of `response`.
async fn answer(response: Response) -> anyhow::Result<(StatusCode, Vec<(String, String)>, String)> {
    let status = response.status();
    let mut headers = response
        .headers()
        .iter()
        .filter(|(name, _)| *name != reqwest::header::DATE)
        .map(|(name, value)| Ok((name.to_string(), value.to_str()?.to_string())))
        .collect::<anyhow::Result<Vec<_>>>()?;
    headers.sort();
    Ok((status, headers, response.text().await?))
}

#[test]
#[timeout("2 minutes")]
async fn get_starts_an_invocation_and_streams_items_and_the_result(
    #[dimension(db)] http: &HttpTestContext,
) -> anyhow::Result<()> {
    let agent = SseAgent::new(http);
    let response = agent.start("sse-report?count=5&delay_ms=20").await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header(response.headers(), CONTENT_TYPE.as_str()),
        "text/event-stream"
    );
    assert_eq!(
        header(response.headers(), CACHE_CONTROL.as_str()),
        "no-store"
    );
    assert_invocation_receipt(http, &response).await?;

    let events = SseReader::new(response).rest().await?;
    assert_eq!((&events[0].name, &events[0].data), (&None, &None));
    assert_eq!(items(&events)?, expected_items(1..=5));
    assert_ends_with(&events, "end", report_end(5))?;
    assert_eq!(
        events.iter().map(id).collect::<HashSet<_>>().len(),
        events.len(),
        "every event has its own ID"
    );
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn a_dropped_reader_resumes_after_its_last_event_without_a_second_invocation(
    #[dimension(db)] http: &HttpTestContext,
) -> anyhow::Result<()> {
    let agent = SseAgent::new(http);
    let route = "sse-report?count=8&delay_ms=100";
    let first = agent.start(route).await?;
    let invocation_id = header(first.headers(), "golem-invocation-id");
    let mut first = SseReader::new(first);
    let start = first.next().await?.expect("the start event");
    drop(first);

    // Only the start event arrived, so the resume returns every item.
    let resumed = agent.resume(route, id(&start)).await?;
    assert_eq!(resumed.status(), StatusCode::OK);
    assert_eq!(
        header(resumed.headers(), "golem-invocation-id"),
        invocation_id
    );
    let mut resumed = SseReader::new(resumed);
    let mut seen = Vec::new();
    while seen.len() < 3 {
        seen.push(resumed.next().await?.expect("an item"));
    }
    drop(resumed);
    assert_eq!(items(&seen)?, expected_items(1..=3));

    let rest = SseReader::new(agent.resume(route, id(&seen[2])).await?)
        .rest()
        .await?;
    assert_eq!(items(&rest)?, expected_items(4..=8));
    assert_ends_with(&rest, "end", report_end(8))?;

    // The ended stream still replays from an earlier position, and its last ID ends the
    // reconnects of an `EventSource`.
    let replay = SseReader::new(agent.resume(route, id(&rest[1])).await?)
        .rest()
        .await?;
    assert_eq!(replay, rest[2..]);
    let ended = agent.resume(route, id(rest.last().unwrap())).await?;
    assert_eq!(ended.status(), StatusCode::NO_CONTENT);
    assert_eq!(agent.invocations().await?, 1);
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn the_end_event_waits_for_an_invocation_that_outlives_its_stream(
    #[dimension(db)] http: &HttpTestContext,
) -> anyhow::Result<()> {
    const WORK: Duration = Duration::from_secs(4);
    let route = format!("sse-working?work_ms={}", WORK.as_millis());
    let started = Instant::now();
    let mut events = SseReader::new(SseAgent::new(http).start(&route).await?);
    events.next().await?.expect("the start event");
    let item = events.next().await?.expect("the item");
    assert_eq!(item.json()?, json!("item-1"));
    assert!(started.elapsed() < WORK, "the item does not wait");

    let rest = events.rest().await?;
    assert!(started.elapsed() >= WORK, "the end event waits");
    assert_eq!(items(&rest)?, Vec::<Value>::new());
    assert_ends_with(&rest, "end", report_end(1))
}

#[test]
#[timeout("2 minutes")]
async fn a_failed_stream_ends_with_a_failure_event(
    #[dimension(db)] http: &HttpTestContext,
) -> anyhow::Result<()> {
    let agent = SseAgent::new(http);
    let route = "sse-failing?fail_after=3";
    let events = SseReader::new(agent.start(route).await?).rest().await?;
    assert_eq!(items(&events)?, expected_items(1..=3));
    let failure = events.last().unwrap();
    assert_eq!(failure.name.as_deref(), Some("failure"));
    let error = failure.json()?;
    assert_eq!(error["kind"], "failed");
    assert_eq!(
        error["value"]["value"],
        json!({"kind": "string", "value": "out of paper"})
    );

    let ended = agent.resume(route, id(failure)).await?;
    assert_eq!(ended.status(), StatusCode::NO_CONTENT);
    assert_eq!(agent.invocations().await?, 1);
    Ok(())
}

/// The failure is larger than a gRPC message may be, so no read of the stream can return it.
#[test]
#[timeout("2 minutes")]
async fn a_stream_with_an_oversized_failure_still_resumes_and_ends(
    #[dimension(db)] http: &HttpTestContext,
) -> anyhow::Result<()> {
    let agent = SseAgent::new(http);
    let route = format!(
        "sse-failing-report?fail_after=3&reason_bytes={}",
        33 * 1024 * 1024
    );
    let events = SseReader::new(agent.start(&route).await?).rest().await?;
    assert_eq!(items(&events)?, expected_items(1..=3));
    let failure = events.last().unwrap();
    assert_eq!(failure.name.as_deref(), Some("failure"));
    assert_eq!(failure.json()?["kind"], "resource-exhausted");

    let resumed = agent.resume(&route, id(&events[1])).await?;
    assert_eq!(resumed.status(), StatusCode::OK);
    assert_eq!(SseReader::new(resumed).rest().await?, events[2..]);
    let ended = agent.resume(&route, id(failure)).await?;
    assert_eq!(ended.status(), StatusCode::NO_CONTENT);
    assert_eq!(agent.invocations().await?, 1);
    Ok(())
}

/// The new deployment gives the output stream another field name, and the invocation keeps running
/// the component revision that it started on.
#[test]
#[timeout("2 minutes")]
async fn a_stream_resumes_after_a_deployment_renames_its_output_field(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let http = HttpTestContext::builder("it_agent_update_v1_release", "it:agent-update")
        .agents(["SseRenameTest"])
        .build(deps)
        .await?;
    let path = |id: &str, method: &str| format!("/sse-rename-agents/{id}/{method}");
    let stream = path("renamed", "stream");
    let events = SseReader::new(http.get(&stream).send().await?)
        .rest()
        .await?;
    assert_eq!(items(&events)?, expected_items(1..=3));
    let end = json!({"outcome": {"kind": "completed"}, "result": {"label": "report"}});
    assert_ends_with(&events, "end", end)?;

    http.user
        .update_component(&http.component_id, "it_agent_update_v2_release")
        .await?;
    http.user
        .deploy_environment_with(http.env_id, |deployment| {
            deployment.agent_secret_defaults =
                fixture_agent_secret_defaults("it_agent_update_v2_release");
        })
        .await?;
    // A new agent runs the deployed revision.
    loop {
        let agent = Uuid::new_v4().to_string();
        let revision = http.get(&path(&agent, "revision")).send().await?;
        if revision.status() == StatusCode::OK && revision.json::<u32>().await? == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let resume = |event: &SseEvent| http.get(&stream).header("Last-Event-ID", id(event)).send();
    for seen in [0, 2] {
        let resumed = resume(&events[seen]).await?;
        assert_eq!(resumed.status(), StatusCode::OK);
        assert_eq!(SseReader::new(resumed).rest().await?, events[seen + 1..]);
    }
    let ended = resume(events.last().unwrap()).await?;
    assert_eq!(ended.status(), StatusCode::NO_CONTENT);
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn an_event_id_of_no_known_invocation_answers_as_unknown(
    #[dimension(db)] http: &HttpTestContext,
) -> anyhow::Result<()> {
    let route = "sse-report?count=2&delay_ms=0";
    let agent = SseAgent::new(http);
    let events = SseReader::new(agent.start(route).await?).rest().await?;
    let own = id(&events[1]);

    // The ID is genuine, and the agent of the URL does not exist.
    let unknown = agent_less_answer(http, route, own).await?;
    assert_eq!(unknown.0, StatusCode::NOT_FOUND);
    assert_eq!(unknown.2, "");

    let other = SseAgent::new(http);
    let other_events = SseReader::new(other.start(route).await?).rest().await?;
    let mut altered = own.to_string();
    let last = altered.pop().unwrap();
    altered.push(if last == 'A' { 'E' } else { 'A' });
    for (what, event_id) in [
        ("forged", "gai1_AAAA"),
        ("bare offset", "0000000000000001_0000000000000000"),
        ("altered", altered.as_str()),
        ("foreign", id(&other_events[1])),
    ] {
        let response = agent.resume(route, event_id).await?;
        assert_no_invocation_receipt(&response);
        assert_eq!(answer(response).await?, unknown, "{what}");
    }
    // An ID of one route of the agent does not open another one.
    let response = agent.resume("sse-failing?fail_after=1", own).await?;
    assert_eq!(answer(response).await?, unknown);

    assert_eq!(agent.invocations().await?, 1);
    Ok(())
}

/// The answer to a resume on an agent that was never created.
async fn agent_less_answer(
    http: &HttpTestContext,
    route: &str,
    event_id: &str,
) -> anyhow::Result<(StatusCode, Vec<(String, String)>, String)> {
    let missing = SseAgent::new(http).resume(route, event_id).await?;
    assert_no_invocation_receipt(&missing);
    answer(missing).await
}
