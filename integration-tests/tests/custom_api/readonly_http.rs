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

//! HTTP integration tests for the read-only agent method feature (tests
//! H1..H5).
//!
//! The tests (H2 and H4 are split into several scenarios) exercise the
//! `ReadonlyAgent` agent declared in the shared
//! `agent-sdk-rust` test component. They drive the worker-service HTTP layer
//! through `HttpTestContext` and assert the cache-header contract documented
//! in `golem-worker-service/src/custom_api/call_agent/cache_headers.rs`:
//!
//! - `Cache-Control: <visibility>, no-cache` for `UntilWrite`
//! - `Cache-Control: <visibility>, max-age=<floor(d,1s)>` for `Ttl(d)`
//! - `ETag` only when the cache policy supports revalidation
//! - `If-None-Match` short-circuits to `304 Not Modified` when the ETag
//!   matches the current `(fingerprint, oplog-index)`
//! - Anonymous responses vary on credential headers independently of principal usage
//! - Authenticated responses are private and require revalidation

use super::{
    assert_invocation_receipt, assert_json_content_type, assert_no_invocation_receipt,
    assert_varies_on_credentials,
};
use crate::custom_api::http_test_context::{HttpTestContext, per_database_test_context};
use golem_common::model::oplog::PublicOplogEntry;
use golem_common::model::{AgentId, OplogIndex, OwnedAgentId};
use golem_test_framework::config::EnvBasedTestDependencies;
use golem_test_framework::dsl::{TestDsl, poll_until};
use pretty_assertions::assert_eq;
use reqwest::header::{AsHeaderName, CACHE_CONTROL, CONTENT_LENGTH, ETAG, IF_NONE_MATCH};
use reqwest::{Response, StatusCode};
use serde_json::{Value, json};
use std::time::Duration;
use test_r::define_matrix_dimension;
use test_r::{inherit_test_dep, test};

inherit_test_dep!(EnvBasedTestDependencies);
inherit_test_dep!(
    #[tagged_as("postgres")]
    EnvBasedTestDependencies
);
inherit_test_dep!(
    #[tagged_as("sqlite")]
    EnvBasedTestDependencies
);

const AGENT_PATH_PREFIX: &str = "/readonly-agents/h-agent";
const INCREMENT_WITH_HEADERS_PATH: &str = "/readonly-agents/invocation-headers/increment";
// Use a distinct path so H2 doesn't interfere with H3's writes.
const H2_PATH: &str = "/readonly-agents/h2-agent/count";
// A path of its own, so the unknown-query check does not read the agent of H2.
const H2_QUERY_PATH: &str = "/readonly-agents/h2q-agent/count";
const H4_PRINCIPAL_AWARE_PATH: &str = "/readonly-agents/h4p-agent/count-for";
const TTL_PATH: &str = "/readonly-agents/h5-agent/ttl-count";

/// How long a read may take to append its `AgentInvocationSettled`.
const SETTLE_DEADLINE: Duration = Duration::from_secs(30);
const SETTLE_POLL_INTERVAL: Duration = Duration::from_millis(50);

async fn build_test_context(deps: &EnvBasedTestDependencies) -> HttpTestContext {
    HttpTestContext::builder("golem_it_agent_sdk_rust_release", "golem-it:agent-sdk-rust")
        .agents(["ReadonlyAgent"])
        .build(deps)
        .await
        .unwrap()
}

per_database_test_context!(HttpTestContext, build_test_context);

define_matrix_dimension!(db: HttpTestContext -> "postgres", "sqlite");

/// The value of the header `name` of `response`, or `None` when it is missing or not text.
fn header(response: &Response, name: impl AsHeaderName) -> Option<&str> {
    response.headers().get(name).and_then(|v| v.to_str().ok())
}

/// A GET of `path` that revalidates `etag` with `If-None-Match`.
async fn revalidate(agent: &HttpTestContext, path: &str, etag: &str) -> anyhow::Result<Response> {
    Ok(agent.get(path).header(IF_NONE_MATCH, etag).send().await?)
}

/// Asserts that `response` is a `304 Not Modified` that echoes `etag` and `cache_control`, so
/// caches can refresh their freshness state without re-downloading the body.
fn assert_not_modified(response: &Response, etag: &str, cache_control: &str) {
    assert_eq!(
        response.status(),
        StatusCode::NOT_MODIFIED,
        "If-None-Match with the current ETag must return 304"
    );
    let response_etag = header(response, ETAG).expect("304 response must include an ETag");
    assert_eq!(response_etag, etag, "304 must preserve the original ETag");
    let response_cache_control =
        header(response, CACHE_CONTROL).expect("304 response must include Cache-Control");
    assert_eq!(response_cache_control, cache_control);
}

/// The agent and the oplog index that an ETag
/// `"<environment-id>/<agent-id>/<fingerprint>/<caller>:<oplog-index>"` names.
fn etag_agent_and_index(
    agent: &HttpTestContext,
    etag: &str,
) -> anyhow::Result<(OwnedAgentId, u64)> {
    let inner = etag.trim_matches('"');
    let (token, index) = inner
        .rsplit_once(':')
        .ok_or_else(|| anyhow::anyhow!("malformed ETag {etag}"))?;
    let agent_id = token
        .split('/')
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("malformed ETag {etag}"))?;
    Ok((
        OwnedAgentId::new(agent.env_id, &AgentId(agent_id.parse()?)),
        index.parse()?,
    ))
}

/// Waits until the oplog of `agent_id` has an `AgentInvocationSettled` after `index`.
async fn wait_for_settlement_after(
    agent: &HttpTestContext,
    agent_id: &OwnedAgentId,
    index: u64,
) -> anyhow::Result<()> {
    poll_until(
        SETTLE_DEADLINE,
        SETTLE_POLL_INTERVAL,
        "the read to settle",
        || async move {
            let settled = agent
                .user
                .get_oplog(agent_id, OplogIndex::INITIAL)
                .await?
                .iter()
                .any(|entry| {
                    u64::from(entry.oplog_index) > index
                        && matches!(entry.entry, PublicOplogEntry::AgentInvocationSettled(_))
                });
            Ok(if settled {
                Ok(())
            } else {
                Err(format!(
                    "no AgentInvocationSettled after oplog index {index}"
                ))
            })
        },
    )
    .await
}

#[test]
async fn same_idempotency_key_gets_distinct_invocations(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let mut ids = Vec::new();
    for count in [1, 2] {
        let response = agent
            .post(INCREMENT_WITH_HEADERS_PATH)
            .header("Idempotency-Key", "Same/Case-Sensitive:Key")
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        ids.push(assert_invocation_receipt(agent, &response).await?);
        assert_eq!(response.json::<Value>().await?, json!(count.to_string()));
    }
    assert_eq!(ids[0].agent_id(), ids[1].agent_id());
    assert_ne!(ids[0].id(), ids[1].id());
    Ok(())
}

#[test]
async fn failed_invocation_has_a_receipt(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let failed = agent
        .get("/readonly-agents/invocation-failure/fail")
        .send()
        .await?;
    assert_eq!(failed.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_invocation_receipt(agent, &failed).await?;
    Ok(())
}

#[test]
async fn empty_idempotency_key_is_rejected(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let invalid = agent
        .post(INCREMENT_WITH_HEADERS_PATH)
        .header("Idempotency-Key", "")
        .send()
        .await?;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    assert_no_invocation_receipt(&invalid);
    assert!(invalid.text().await?.contains("Idempotency-Key"));
    Ok(())
}

// ---------------------------------------------------------------------------
// H1 — GET on a read-only method emits ETag and Cache-Control
// ---------------------------------------------------------------------------

#[test]
#[tracing::instrument]
async fn h1_get_returns_etag_and_cache_control(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let response = agent
        .get(&format!("{AGENT_PATH_PREFIX}/count"))
        .send()
        .await?;

    assert_eq!(response.status(), StatusCode::OK);
    assert_json_content_type(&response);

    let cache_control = header(&response, CACHE_CONTROL).expect("expected Cache-Control header");
    assert_eq!(
        cache_control, "public, no-cache",
        "an anonymous UntilWrite read must emit `public, no-cache`"
    );

    let etag =
        header(&response, ETAG).expect("expected ETag header for an UntilWrite read-only method");
    assert!(
        etag.starts_with('"') && etag.ends_with('"'),
        "ETag must be a strong validator (quoted), got {etag}"
    );

    let body: Value = response.json().await?;
    assert_eq!(body, json!("0"));

    Ok(())
}

// ---------------------------------------------------------------------------
// H2 — If-None-Match with current ETag returns 304 Not Modified
// ---------------------------------------------------------------------------

#[test]
#[tracing::instrument]
async fn h2_if_none_match_returns_304(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let etag = revalidate_before_settlement(agent).await?;
    revalidate_after_settlement(agent, &etag).await?;
    invalidate_with_a_write(agent, &etag).await?;
    Ok(())
}

/// Reads the H2 agent, revalidates the read at once and returns its ETag.
async fn revalidate_before_settlement(agent: &HttpTestContext) -> anyhow::Result<String> {
    let first = agent.get(H2_PATH).send().await?;
    assert_eq!(first.status(), StatusCode::OK);
    let etag = header(&first, ETAG)
        .expect("expected ETag header on first GET")
        .to_string();

    let revalidated = revalidate(agent, H2_PATH, &etag).await?;

    // 304 responses must echo the same ETag and Cache-Control so caches can
    // refresh their freshness state without re-downloading the body.
    assert_not_modified(&revalidated, &etag, "public, no-cache");
    assert_no_invocation_receipt(&revalidated);

    // 304 responses must not include a body.
    if let Some(len) = header(&revalidated, CONTENT_LENGTH) {
        assert_eq!(len, "0", "304 response must have Content-Length: 0");
    }
    let body = revalidated.text().await?;
    assert!(body.is_empty(), "304 response body must be empty");
    Ok(etag)
}

async fn revalidate_after_settlement(agent: &HttpTestContext, etag: &str) -> anyhow::Result<()> {
    // The result is recorded before its background work drains, and the
    // `AgentInvocationSettled` after the drain does not change the state the
    // ETag names: revalidation still hits once the settlement is in the oplog.
    let (agent_id, finished) = etag_agent_and_index(agent, etag)?;
    wait_for_settlement_after(agent, &agent_id, finished).await?;
    let settled = revalidate(agent, H2_PATH, etag).await?;
    assert_eq!(settled.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(header(&settled, ETAG), Some(etag));
    Ok(())
}

async fn invalidate_with_a_write(agent: &HttpTestContext, etag: &str) -> anyhow::Result<()> {
    // A write after the settlement still invalidates the validator.
    let write = agent
        .post("/readonly-agents/h2-agent/increment")
        .send()
        .await?;
    assert_eq!(write.status(), StatusCode::OK);
    let after_write = revalidate(agent, H2_PATH, etag).await?;
    assert_eq!(after_write.status(), StatusCode::OK);
    let new_etag = header(&after_write, ETAG)
        .expect("expected ETag after the write")
        .to_string();
    assert_ne!(new_etag, etag);
    assert_eq!(after_write.json::<Value>().await?, json!("1"));
    let current = revalidate(agent, H2_PATH, &new_etag).await?;
    assert_eq!(current.status(), StatusCode::NOT_MODIFIED);
    Ok(())
}

#[test]
#[tracing::instrument]
async fn h2_an_unknown_query_parameter_is_rejected(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let first = agent.get(H2_QUERY_PATH).send().await?;
    assert_eq!(first.status(), StatusCode::OK);
    let etag = header(&first, ETAG)
        .expect("expected ETag header on first GET")
        .to_string();

    let unknown_query = revalidate(agent, &format!("{H2_QUERY_PATH}?v=3"), &etag).await?;
    assert_eq!(unknown_query.status(), StatusCode::BAD_REQUEST);
    assert!(unknown_query.text().await?.contains("v"));

    Ok(())
}

// ---------------------------------------------------------------------------
// H3 — write between reads invalidates the ETag (200 with new ETag)
// ---------------------------------------------------------------------------

#[test]
#[tracing::instrument]
async fn h3_etag_invalidates_after_write(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let path = "/readonly-agents/h3-agent/count";
    let increment_path = "/readonly-agents/h3-agent/increment";

    // Initial GET to mint an ETag.
    let first = agent.get(path).send().await?;
    assert_eq!(first.status(), StatusCode::OK);
    let initial_etag = header(&first, ETAG)
        .expect("expected ETag on first GET")
        .to_string();

    // Mutating write: increment the counter.
    let write = agent.post(increment_path).send().await?;
    assert_eq!(write.status(), StatusCode::OK);

    // Re-validate with the stale ETag: must NOT be 304.
    let revalidated = revalidate(agent, path, &initial_etag).await?;
    assert_eq!(
        revalidated.status(),
        StatusCode::OK,
        "after a write, a stale If-None-Match must NOT return 304"
    );

    let new_etag = header(&revalidated, ETAG)
        .expect("expected ETag on post-write GET")
        .to_string();
    assert_ne!(
        new_etag, initial_etag,
        "ETag must advance after a non-read-only write"
    );

    let body: Value = revalidated.json().await?;
    assert_eq!(body, json!("1"));

    Ok(())
}

// ---------------------------------------------------------------------------
// Anonymous reads are public and vary on credentials, regardless of principal usage.
// ---------------------------------------------------------------------------

#[test]
#[tracing::instrument]
async fn h4_anonymous_request_without_credentials_is_public_with_vary(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let response = agent.get("/readonly-agents/h4u-agent/count").send().await?;
    assert_eq!(response.status(), StatusCode::OK);

    let cache_control = header(&response, CACHE_CONTROL).expect("expected Cache-Control header");
    assert_eq!(
        cache_control, "public, no-cache",
        "an anonymous UntilWrite read must emit `public, no-cache`"
    );

    assert_varies_on_credentials(response.headers(), "the anonymous read without credentials");

    Ok(())
}

#[test]
#[tracing::instrument]
async fn h4_anonymous_principal_aware_read_is_public_and_varies_on_credentials(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let response = agent.get(H4_PRINCIPAL_AWARE_PATH).send().await?;
    assert_eq!(response.status(), StatusCode::OK);

    let cache_control = header(&response, CACHE_CONTROL).expect("expected Cache-Control header");
    assert_eq!(
        cache_control, "public, no-cache",
        "anonymous UntilWrite read must emit `public, no-cache`"
    );

    assert_varies_on_credentials(response.headers(), "the anonymous principal-aware read");

    Ok(())
}

// A request that carries a credential the route does not verify is still anonymous, so its read
// stays public; it varies on the credential headers, so no cache gives it to another request.
#[test]
#[tracing::instrument]
async fn h4_an_unverified_credential_leaves_the_read_public_and_varying_on_credentials(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let response = agent
        .get(H4_PRINCIPAL_AWARE_PATH)
        .header("Authorization", "Bearer not-a-session")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);

    let cache_control = header(&response, CACHE_CONTROL).expect("expected Cache-Control header");
    assert_eq!(
        cache_control, "public, no-cache",
        "a credential that the route does not verify leaves the caller anonymous: `public, no-cache`"
    );

    assert_varies_on_credentials(response.headers(), "the read with an unverified credential");

    Ok(())
}

// ---------------------------------------------------------------------------
// H5 — Ttl cache policy emits `max-age=<seconds>`
// ---------------------------------------------------------------------------

#[test]
#[tracing::instrument]
async fn h5_ttl_method_returns_max_age(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let response = agent.get(TTL_PATH).send().await?;
    assert_eq!(response.status(), StatusCode::OK);

    let cache_control = header(&response, CACHE_CONTROL).expect("expected Cache-Control header");
    // The agent is declared with `#[read_only(cache = "ttl", ttl = "2s")]`
    // and the request is anonymous, so visibility must be `public`
    // and `max-age` must be 2 seconds (floor of 2s).
    assert_eq!(
        cache_control, "public, max-age=2",
        "TTL read must emit `public, max-age=2`, got {cache_control}"
    );

    // TTL still supports revalidation, so an ETag must be emitted as well.
    let etag = header(&response, ETAG)
        .expect("TTL read must also emit an ETag for conditional GETs")
        .to_string();

    let revalidated = revalidate(agent, TTL_PATH, &etag).await?;
    assert_not_modified(&revalidated, &etag, "public, max-age=2");

    Ok(())
}
