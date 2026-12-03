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
use crate::otlp_plugin::post_with_trace;
use axum::http::HeaderMap;
use axum::routing::post;
use axum::{Json, Router};
use golem_common::model::invocation_context::{SpanId, TraceId};
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended, poll_until};
use golem_test_framework::local_http::LocalHttpServer;
use integration_tests::registry::deploy_http_agent;
use reqwest::header::HeaderValue;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tracing::info;

inherit_test_dep!(Tracing);
inherit_test_dep!(EnvBasedTestDependencies);

const CONTEXT_TIMEOUT: Duration = Duration::from_secs(30);
const CONTEXT_POLL: Duration = Duration::from_secs(1);

/// An invocation context that the agent posted, with its trace headers.
struct Received {
    body: Value,
    traceparent: Option<HeaderValue>,
    tracestate: Option<HeaderValue>,
}

/// The number of spans in a posted invocation context.
fn span_count(context: &Value) -> usize {
    context
        .as_object()
        .unwrap()
        .get("spans")
        .unwrap()
        .as_array()
        .unwrap()
        .len()
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn invocation_context_test(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;

    let received = Arc::new(Mutex::new(Vec::<Received>::new()));
    let server = LocalHttpServer::serve(Router::new().route(
        "/invocation-context",
        post({
            let received = received.clone();
            move |headers: HeaderMap, body: Json<Value>| async move {
                received.lock().unwrap().push(Received {
                    body: body.0,
                    traceparent: headers.get("traceparent").cloned(),
                    tracestate: headers.get("tracestate").cloned(),
                });
                "ok"
            }
        }),
    ))
    .await?;

    user.component(&env.id, "golem_it_agent_invocation_context_release")
        .name("golem-it:agent-invocation-context")
        .with_env(
            "InvocationContextAgent",
            vec![("PORT".to_string(), server.port().to_string())],
        )
        .store()
        .await?;
    let domain = deploy_http_agent(&user, &env.id, "InvocationContextAgent").await?;

    let trace_id = TraceId::generate();
    let parent_span_id = SpanId::generate();
    let trace_state = "xxx=yyy";

    let (status, _) = post_with_trace(
        deps,
        &domain,
        "/vigoo/test-path-1",
        &trace_id,
        &parent_span_id,
        trace_state,
    )
    .await?;

    poll_until(
        CONTEXT_TIMEOUT,
        CONTEXT_POLL,
        "three invocation contexts",
        || {
            let received = &received;
            async move {
                let count = received.lock().unwrap().len();
                Ok(if count == 3 {
                    Ok(())
                } else {
                    Err(format!("{count} received"))
                })
            }
        },
    )
    .await?;

    let received = std::mem::take(&mut *received.lock().unwrap());
    drop(server);
    let dump: Vec<_> = received.iter().map(|received| &received.body).collect();
    info!("{:#?}", dump);

    assert!(status.is_success());
    assert_eq!(received.len(), 3);
    assert!(
        received
            .iter()
            .all(|received| received.traceparent.is_some())
    );
    assert!(
        received
            .iter()
            .all(|received| received.tracestate == Some(HeaderValue::from_static(trace_state)))
    );

    assert_eq!(span_count(dump[0]), 3); // root, gateway, invoke-exported-function
    assert_eq!(span_count(dump[1]), 6); // + rpc-connection, rpc-invocation, invoke-exported-function
    assert_eq!(span_count(dump[2]), 11); // + custom1, custom2, rpc-connection, rpc-invocation, invoke-exported-function
    assert_eq!(
        dump[2]
            .as_object()
            .unwrap()
            .get("spans")
            .unwrap()
            .as_array()
            .unwrap()[9] // last but one
            .as_object()
            .unwrap()
            .get("request.uri"),
        Some(&Value::String("/vigoo/test-path-1".to_string()))
    );
    assert_eq!(
        dump[2].as_object().unwrap().get("trace_id"),
        Some(&Value::String(format!("{trace_id}")))
    );

    Ok(())
}
