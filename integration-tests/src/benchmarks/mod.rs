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

use futures_concurrency::future::Join;
use golem_common::model::IdempotencyKey;
use golem_common::model::agent::{OwnedAgentId, ParsedAgentKey};
use golem_common::model::component::ComponentDto;
use golem_common::model::domain_registration::Domain;
use golem_common::model::environment::EnvironmentId;
use golem_common::schema::{SchemaValue, TypedSchemaValue};
use golem_common::{agent_key, data_value};
use golem_test_framework::benchmark::{
    BenchmarkError, BenchmarkRecorder, BenchmarkResultValue, InvocationErrorClass, ResultKey,
    classify_client_error, classify_invocation_error,
};
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{BenchmarkTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use opentelemetry::propagation::TextMapPropagator;
use reqwest::header::{HeaderName, HeaderValue};
use reqwest::{Client, Request};
use std::collections::HashMap;
use std::str::FromStr;
use std::time::{Duration, SystemTime};
use tracing::{Instrument, info, warn};
use tracing_opentelemetry::OpenTelemetrySpanExt;

pub mod cleanup;
pub mod cold_start_fixture;
pub mod cold_start_unknown;
pub mod density;
pub mod durability_overhead;
pub mod idempotency_key;
pub mod latency;
pub mod lifecycle;
pub mod mcp_latency;
pub mod overlap;
mod public_invocation;
pub mod sleep;
pub mod streaming;
pub mod streaming_history;
pub mod streaming_recovery;
pub mod throughput;
pub mod throughput_effect;

pub use crate::agents::{lookup_keyed_agent, lookup_keyed_agents};
// Re-export cleanup helpers so callers can use the flat `benchmarks::*` path.
pub use cleanup::{cleanup_account, cleanup_env_and_app, cleanup_user_state};

/// Injects the current tracing span's OpenTelemetry trace context
/// (traceparent/tracestate) into a reqwest Request's headers so that
/// downstream services can link their spans to the benchmark's trace.
fn inject_trace_context(request: &mut Request) {
    let current_span = tracing::Span::current();
    let otel_context = current_span.context();

    let propagator = opentelemetry_sdk::propagation::TraceContextPropagator::new();
    let mut carrier = HashMap::new();
    propagator.inject_context(&otel_context, &mut carrier);

    for (key, value) in carrier {
        if let (Ok(name), Ok(val)) = (HeaderName::from_str(&key), HeaderValue::from_str(&value)) {
            request.headers_mut().insert(name, val);
        }
    }
}

/// The domain of an environment's deployment: under the cloud's apps base domain in cloud mode,
/// under `golem.cloud` otherwise.
pub fn deployment_domain(deps: &BenchmarkTestDependencies, env_id: &EnvironmentId) -> Domain {
    Domain(format!(
        "{env_id}.{}",
        deps.apps_base_domain().unwrap_or("golem.cloud")
    ))
}

/// The base URL that reaches `domain`. Cloud mode reaches the domain itself through the apps
/// gateway. The other modes reach the worker service's custom request port, so the requests
/// must name the domain in their `Host` header.
pub fn deployment_base_url(deps: &BenchmarkTestDependencies, domain: &Domain) -> String {
    match deps.apps_base_domain() {
        Some(_) => format!("https://{}", domain.0),
        None => format!(
            "http://localhost:{}",
            deps.worker_service().custom_request_port()
        ),
    }
}

pub async fn delete_workers(
    user: &TestUserContext<BenchmarkTestDependencies>,
    agent_ids: &[OwnedAgentId],
    recorder: &BenchmarkRecorder,
) {
    info!("Deleting {} workers...", agent_ids.len());
    let results = agent_ids
        .iter()
        .map(|agent_id| user.delete_worker(agent_id))
        .collect::<Vec<_>>()
        .join()
        .await;
    for result in results {
        if let Err(err) = result {
            warn!(error = ?err, "Failed to delete worker");
            recorder.failure(
                &ResultKey::primary("cleanup-delete-worker"),
                format!("{err:?}"),
            );
        }
    }
    info!("Deleting {} workers completed", agent_ids.len());
}

/// Longest failure message kept per failed attempt. Response bodies can be
/// large; the report needs enough to diagnose, not the whole payload.
const MAX_FAILURE_MESSAGE_LEN: usize = 500;

fn failure_message(message: String) -> String {
    if message.len() <= MAX_FAILURE_MESSAGE_LEN {
        message
    } else {
        let mut end = MAX_FAILURE_MESSAGE_LEN;
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}... ({} bytes total)", &message[..end], message.len())
    }
}

#[derive(Debug)]
pub struct InvokeResult {
    pub value: Vec<SchemaValue>,
    pub agent_id: Option<OwnedAgentId>,
    pub retries: usize,
    pub timeouts: usize,
    pub accumulated_time: Duration,
    /// One message per failed attempt (retry or timeout), in order.
    pub failures: Vec<String>,
}

/// Checks a fixture on a disposable stack before creating the measured cold-start stack.
pub async fn validate_sdk_component(
    mode: &golem_test_framework::config::benchmark::TestMode,
    language: &golem_test_framework::benchmark::languages::BenchmarkLanguage,
    verbosity: tracing::Level,
    disable_compilation_cache: bool,
    otlp: bool,
) -> golem_test_framework::benchmark::BenchmarkResultValue {
    use golem_test_framework::benchmark::BenchmarkError;
    use golem_test_framework::config::benchmark::TestMode;

    if !matches!(mode, TestMode::Spawned { .. }) {
        return Err(BenchmarkError::new(
            "fixture-validation",
            "Cold SDK fixture validation requires spawned mode to isolate executor and compilation caches",
        ));
    }
    let deps =
        BenchmarkTestDependencies::new(mode, verbosity, 1, disable_compilation_cache, otlp).await;
    let result = async {
        let user = deps
            .user()
            .await
            .map_err(|error| BenchmarkError::new("fixture-validation", error))?;
        let (_, env) = user
            .app_and_env()
            .await
            .map_err(|error| BenchmarkError::new("fixture-validation", error))?;
        let component = user
            .component(&env.id, language.fixture)
            .unique()
            .store()
            .await
            .map_err(|error| BenchmarkError::new("fixture-validation", error))?;
        let agent = agent_key!(language.agent_type, "fixture-validation");
        validate_sdk_fixture(
            &user,
            &component,
            &agent,
            language,
            &BenchmarkRecorder::new(),
            &[],
        )
        .await
    }
    .await;
    deps.kill_all().await;
    result
}

/// Checks a deployed fixture without timing or retrying its calls.
pub async fn validate_sdk_fixture(
    user: &TestUserContext<BenchmarkTestDependencies>,
    component: &ComponentDto,
    agent: &ParsedAgentKey,
    language: &golem_test_framework::benchmark::languages::BenchmarkLanguage,
    recorder: &BenchmarkRecorder,
    keys: &[ResultKey],
) -> golem_test_framework::benchmark::BenchmarkResultValue {
    let mut checks = vec![(
        "echo",
        data_value!("héllö 世界 🦀"),
        SchemaValue::String("héllö 世界 🦀".into()),
    )];
    for (n, expected) in [(0, 0), (2, 0), (3, 6), (5, 10)] {
        checks.push((
            "cpu_intensive",
            data_value!(n as f64),
            SchemaValue::U32(expected),
        ));
    }
    for n in [0, 100_000] {
        checks.push((
            "large_input",
            data_value!(vec![0u8; n]),
            SchemaValue::U32(n as u32),
        ));
    }
    for (method, input, expected) in checks {
        let result = user
            .invoke_and_await_agent(component, agent, language.method_name(method), input)
            .await;
        let error = match result {
            Ok(result) => {
                let actual = result.into_return_value();
                (actual != Some(expected.clone()))
                    .then(|| format!("{method}: expected {expected:?}, got {actual:?}"))
            }
            Err(error) => Some(format!("{method}: {error:?}")),
        };
        if let Some(reason) = error {
            for key in keys {
                recorder.non_measurement(
                    key,
                    golem_test_framework::benchmark::NonMeasurement::Invalid {
                        reason: reason.clone(),
                    },
                );
            }
            return Err(golem_test_framework::benchmark::BenchmarkError::new(
                "fixture-validation",
                reason,
            ));
        }
    }
    Ok(())
}

impl InvokeResult {
    /// Records the invocation under `{prefix}invocation`.
    ///
    /// An invocation that needed a retry or timed out before succeeding is
    /// recorded under `{prefix}invocation-recovered` instead, and every failed
    /// attempt is recorded as a failure against `{prefix}invocation`. The
    /// primary series therefore only measures invocations that succeeded on
    /// the first attempt, and a run with failures says so in its report and
    /// results instead of folding the retry time into the measured numbers.
    pub fn record(&self, recorder: &BenchmarkRecorder, prefix: &str, agent_id: &str) {
        let invocation_key: ResultKey = format!("{prefix}invocation").into();
        let recovered = !self.failures.is_empty();
        let duration_key: ResultKey = if recovered {
            format!("{prefix}invocation-recovered").into()
        } else {
            invocation_key.clone()
        };
        let worker_key = if recovered {
            ResultKey::secondary(format!("{prefix}worker-{agent_id}-recovered"))
        } else {
            ResultKey::secondary(format!("{prefix}worker-{agent_id}"))
        };
        recorder.duration(&duration_key, self.accumulated_time);
        recorder.duration(&worker_key, self.accumulated_time);
        recorder.count(
            &format!("{prefix}invocation-retries").into(),
            self.retries as u64,
        );
        recorder.count(
            &ResultKey::secondary(format!("{prefix}worker-{agent_id}-retries")),
            self.retries as u64,
        );
        recorder.count(
            &format!("{prefix}invocation-timeouts").into(),
            self.timeouts as u64,
        );
        recorder.count(
            &ResultKey::secondary(format!("{prefix}worker-{agent_id}-timeouts")),
            self.timeouts as u64,
        );
    }
}

pub async fn invoke_and_await_agent(
    recorder: &BenchmarkRecorder,
    prefix: &str,
    worker: Option<usize>,
    user: &TestUserContext<BenchmarkTestDependencies>,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
    method_name: &str,
    params: TypedSchemaValue,
) -> BenchmarkResultValue<InvokeResult> {
    async {
        const TIMEOUT: Duration = Duration::from_secs(180);
        const RETRY_DELAY: Duration = Duration::from_millis(100);

        let key = IdempotencyKey::fresh();

        let mut accumulated_time = Duration::from_secs(0);
        let mut retries = 0;
        let mut timeouts = 0;
        let mut failures = Vec::new();

        loop {
            let start = SystemTime::now();
            let result = tokio::time::timeout(
                TIMEOUT,
                user.invoke_and_await_agent_with_key(
                    component,
                    agent_id,
                    &key,
                    method_name,
                    params.clone(),
                ),
            )
            .await;
            let duration = start.elapsed().expect("SystemTime elapsed failed");

            match result {
                Ok(Ok(data_value)) => {
                    accumulated_time += duration;
                    let agent_id = data_value.agent_id().clone();
                    let value = data_value
                        .into_return_value()
                        .map(|v| vec![v])
                        .unwrap_or_default();
                    break Ok(InvokeResult {
                        value,
                        agent_id: Some(agent_id),
                        retries,
                        timeouts,
                        accumulated_time,
                        failures,
                    });
                }
                Ok(Err(e)) => {
                    if let InvocationErrorClass::Invalid(reason) =
                        classify_client_error(&e, &format!("{}/{method_name}", agent_id.agent_type))
                    {
                        recorder.invalidate(reason.clone());
                        return Err(BenchmarkError::invalid("invocation", reason));
                    }
                    println!("Invocation failed, retrying: {e:?}");
                    retries += 1;
                    let failure =
                        failure_message(format!("{method_name} on {agent_id} failed: {e:?}"));
                    recorder.failure(&format!("{prefix}invocation").into(), failure.clone());
                    failures.push(failure);
                    accumulated_time += duration;
                    tokio::time::sleep(RETRY_DELAY).await;
                    user.deps.ensure_all_deps_running().await;
                }
                Err(e) => {
                    // timeout
                    // not counting timeouts into the accumulated time
                    timeouts += 1;
                    let failure = failure_message(format!(
                        "{method_name} on {agent_id} timed out after {TIMEOUT:?}: {e:?}"
                    ));
                    recorder.failure(&format!("{prefix}invocation").into(), failure.clone());
                    failures.push(failure);
                    println!("Invocation timed out, retrying: {e:?}");
                    user.deps.ensure_all_deps_running().await;
                }
            }
        }
    }
    .instrument(tracing::info_span!("invoke_agent", method = method_name))
    .await
    .inspect(|result| {
        if let Some(worker) = worker {
            result.record(recorder, prefix, &worker.to_string());
        }
    })
}

/// Whether a non-success HTTP status is worth retrying.
///
/// 5xx, 408 and 429 are transient: the same request can succeed later. Every
/// other 4xx is a permanent client error — the request is malformed, unroutable
/// or unauthorized, so replaying it byte-for-byte will fail identically forever.
/// Retrying those turns a config bug into an unbounded hang instead of an error.
fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    status.is_server_error()
        || status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
}

pub async fn invoke_and_await_http(
    recorder: &BenchmarkRecorder,
    prefix: &str,
    worker: Option<usize>,
    client: Client,
    request: impl Fn() -> Request,
) -> BenchmarkResultValue<InvokeResult> {
    async {
        const TIMEOUT: Duration = Duration::from_secs(180);
        const RETRY_DELAY: Duration = Duration::from_millis(100);
        /// Upper bound on retries for transient failures. At RETRY_DELAY this is
        /// ~30s of retrying before the benchmark gives up and reports the cause.
        const MAX_RETRIES: usize = 300;
        /// Timeouts are bounded separately: each one already costs TIMEOUT, so a
        /// retry budget of 300 would mean 15 hours of hanging.
        const MAX_TIMEOUTS: usize = 5;

        let key = IdempotencyKey::fresh();

        let mut accumulated_time = Duration::from_secs(0);
        let mut retries = 0;
        let mut timeouts = 0;
        let mut failures = Vec::new();

        loop {
            let start = SystemTime::now();
            let mut req = request();
            let url = req.url().clone();
            req.headers_mut().insert(
                HeaderName::from_str("Idempotency-Key").unwrap(),
                HeaderValue::from_str(&key.value).unwrap(),
            );
            inject_trace_context(&mut req);
            let result = tokio::time::timeout(TIMEOUT, client.execute(req)).await;

            match result {
                Ok(Ok(r)) => {
                    if r.status().is_success() {
                        let body = r.text().await.unwrap_or_default();
                        let duration = start.elapsed().expect("SystemTime elapsed failed");
                        accumulated_time += duration;

                        break Ok(InvokeResult {
                            value: vec![SchemaValue::String(body)],
                            agent_id: None,
                            retries,
                            timeouts,
                            accumulated_time,
                            failures,
                        });
                    } else {
                        // non-200 status. Read the body before deciding what to
                        // do with it: without it a failure is undiagnosable.
                        let status = r.status();

                        if let InvocationErrorClass::Invalid(reason) =
                            classify_invocation_error(Some(status.as_u16()), url.path())
                        {
                            recorder.invalidate(reason.clone());
                            return Err(BenchmarkError::invalid("invocation", reason));
                        }
                        let body = r.text().await.unwrap_or_default();

                        if !is_retryable_status(status) {
                            panic!(
                                "Invocation failed permanently with status {status} for {url}; \
                                 not retrying. Response body: {body}"
                            );
                        }

                        retries += 1;
                        if retries > MAX_RETRIES {
                            panic!(
                                "Invocation still failing with status {status} for {url} after \
                                 {MAX_RETRIES} retries; giving up. Response body: {body}"
                            );
                        }

                        println!(
                            "Invocation returned with status {status} for {url} \
                             (retry {retries}/{MAX_RETRIES}), body: {body}"
                        );
                        let failure = failure_message(format!("status {status} for {url}: {body}"));
                        recorder.failure(&format!("{prefix}invocation").into(), failure.clone());
                        failures.push(failure);
                        let duration = start.elapsed().expect("SystemTime elapsed failed");
                        accumulated_time += duration;
                        tokio::time::sleep(RETRY_DELAY).await;
                    }
                }
                Ok(Err(e)) => {
                    // reqwest error
                    retries += 1;
                    if retries > MAX_RETRIES {
                        panic!(
                            "Invocation to {url} still failing after {MAX_RETRIES} retries; \
                             giving up. Last error: {e:?}"
                        );
                    }
                    println!("Invocation failed, retrying ({retries}/{MAX_RETRIES}): {e:?}");
                    let failure = failure_message(format!("request to {url} failed: {e:?}"));
                    recorder.failure(&format!("{prefix}invocation").into(), failure.clone());
                    failures.push(failure);
                    let duration = start.elapsed().expect("SystemTime elapsed failed");
                    accumulated_time += duration;
                    tokio::time::sleep(RETRY_DELAY).await;
                }
                Err(e) => {
                    // timeout
                    // not counting timeouts into the accumulated time
                    timeouts += 1;
                    if timeouts > MAX_TIMEOUTS {
                        panic!(
                            "Invocation to {url} timed out {MAX_TIMEOUTS} times \
                             ({TIMEOUT:?} each); giving up. Last error: {e:?}"
                        );
                    }
                    println!("Invocation timed out, retrying ({timeouts}/{MAX_TIMEOUTS}): {e:?}");
                    let failure = failure_message(format!(
                        "request to {url} timed out after {TIMEOUT:?}: {e:?}"
                    ));
                    recorder.failure(&format!("{prefix}invocation").into(), failure.clone());
                    failures.push(failure);
                }
            }
        }
    }
    .instrument(tracing::info_span!("invoke_http"))
    .await
    .inspect(|result| {
        if let Some(worker) = worker {
            result.record(recorder, prefix, &worker.to_string());
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    #[test]
    async fn invalidity_and_completed_evidence_survive_a_pending_sibling_deadline() {
        use golem_test_framework::benchmark::{BenchmarkRunResult, InvalidReason, RunConfig};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for status in [200, 503, 403] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0; 4096];
                assert!(stream.read(&mut request).await.unwrap() > 0);
                stream.write_all(format!("HTTP/1.1 {status} Response\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
            }
        });
        let recorder = BenchmarkRecorder::new();
        let client = Client::new();
        let cleaned = std::sync::atomic::AtomicBool::new(false);
        density::finish_cell(
            &recorder,
            "run",
            async {
                let (invocation, ()) = tokio::time::timeout(Duration::from_secs(1), async {
                    tokio::join!(
                        async {
                            for _ in 0..2 {
                                invoke_and_await_http(
                                    &recorder,
                                    "hot-",
                                    Some(0),
                                    client.clone(),
                                    || {
                                        client
                                            .get(format!("http://{address}/anonymous"))
                                            .build()
                                            .unwrap()
                                    },
                                )
                                .await?;
                            }
                            Ok::<_, BenchmarkError>(())
                        },
                        std::future::pending::<()>()
                    )
                })
                .await
                .map_err(|_| anyhow::anyhow!("run deadline exceeded"))?;
                invocation?;
                Ok(())
            },
            async {
                cleaned.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            },
        )
        .await;
        server.await.unwrap();
        let mut run = BenchmarkRunResult::new(RunConfig {
            cluster_size: 1,
            size: 2,
            length: 2,
            disable_compilation_cache: false,
        });
        run.add_iteration(0, recorder);
        let saved: BenchmarkRunResult =
            serde_json::from_value(serde_json::to_value(run).unwrap()).unwrap();
        assert!(cleaned.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(
            saved.invalid_reasons,
            vec![InvalidReason::Authentication {
                route: "/anonymous".into(),
                status: 403
            }]
        );
        assert_eq!(
            saved.iteration_results[0].duration_samples[&ResultKey::primary("hot-invocation")]
                .len(),
            1
        );
        assert_eq!(
            saved.iteration_results[0].failures[&ResultKey::primary("hot-invocation")].len(),
            1
        );
        assert_eq!(saved.failure_count(), 2);
    }

    #[test]
    async fn http_auth_refusal_is_invalid_without_retrying_or_exposing_query() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for status in [401, 403] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0; 4096];
                assert!(stream.read(&mut request).await.unwrap() > 0);
                stream.write_all(format!("HTTP/1.1 {status} Refused\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
            });
            let client = Client::new();
            let recorder = BenchmarkRecorder::new();
            let result = tokio::time::timeout(
                Duration::from_secs(2),
                invoke_and_await_http(&recorder, "", Some(0), client.clone(), || {
                    client
                        .get(format!("http://{address}/anonymous?token=do-not-record"))
                        .build()
                        .unwrap()
                }),
            )
            .await;
            server.await.unwrap();
            let error = result.expect("auth rejection must not retry").unwrap_err();
            assert_eq!(
                recorder.invalid_reasons(),
                vec![error.invalid_reason.clone().unwrap()]
            );
            assert_eq!(
                error.invalid_reason,
                Some(
                    golem_test_framework::benchmark::InvalidReason::Authentication {
                        route: "/anonymous".into(),
                        status
                    }
                )
            );
            assert!(!error.message.contains("do-not-record"));
        }
    }

    #[test]
    async fn http_overload_keeps_retry_and_recovered_sample_accounting() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for status in [503, 200] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0; 4096];
                assert!(stream.read(&mut request).await.unwrap() > 0);
                stream.write_all(format!("HTTP/1.1 {status} Response\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
            }
        });
        let client = Client::new();
        let recorder = BenchmarkRecorder::new();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            invoke_and_await_http(&recorder, "", Some(0), client.clone(), || {
                client
                    .get(format!("http://{address}/call"))
                    .build()
                    .unwrap()
            }),
        )
        .await
        .unwrap()
        .unwrap();
        server.await.unwrap();
        assert_eq!(result.retries, 1);
        assert_eq!(result.failures.len(), 1);
        assert_eq!(
            recorder.failures()[&ResultKey::primary("invocation")].len(),
            1
        );
        assert!(recorder.invalid_reasons().is_empty());
        assert!(
            !recorder
                .durations()
                .contains_key(&ResultKey::primary("invocation"))
        );
        assert_eq!(
            recorder.durations()[&ResultKey::primary("invocation-recovered")].len(),
            1
        );
    }

    #[test]
    async fn cold_fixture_validation_rejects_shared_caches_without_connecting() {
        use clap::Parser;
        use golem_test_framework::benchmark::languages::SCALA;
        use golem_test_framework::config::BenchmarkCliParameters;

        let params = BenchmarkCliParameters::parse_from([
            "benchmarks",
            "benchmark",
            "noop",
            "cloud",
            "--api-url",
            "http://127.0.0.1:1",
            "--apps-base-domain",
            "example.invalid",
            "--admin-account-token",
            "unused-test-token",
        ]);
        let error = tokio::time::timeout(
            Duration::from_secs(1),
            validate_sdk_component(
                params.benchmark_config.mode(),
                &SCALA,
                tracing::Level::WARN,
                true,
                false,
            ),
        )
        .await
        .expect("validation must reject the shared stack without network calls")
        .unwrap_err();
        assert_eq!(error.phase, ResultKey::primary("fixture-validation"));
        assert!(
            error
                .message
                .contains("isolate executor and compilation caches")
        );
    }

    fn result(failures: Vec<String>) -> InvokeResult {
        InvokeResult {
            value: vec![],
            agent_id: None,
            retries: failures.len(),
            timeouts: 0,
            accumulated_time: Duration::from_millis(7),
            failures,
        }
    }

    #[test]
    fn clean_invocation_is_recorded_under_the_primary_key() {
        let recorder = BenchmarkRecorder::new();
        result(vec![]).record(&recorder, "hot-", "3");

        let durations = recorder.durations();
        assert_eq!(
            durations[&ResultKey::primary("hot-invocation")],
            vec![Duration::from_millis(7)]
        );
        assert_eq!(
            durations[&ResultKey::secondary("hot-worker-3")],
            vec![Duration::from_millis(7)]
        );
        assert!(!durations.contains_key(&ResultKey::primary("hot-invocation-recovered")));
        assert!(recorder.failures().is_empty());
    }

    #[test]
    fn recovered_invocation_is_kept_out_of_the_primary_series() {
        let recorder = BenchmarkRecorder::new();
        result(vec!["status 503 for http://x: busy".to_string()]).record(&recorder, "hot-", "3");

        let durations = recorder.durations();
        assert!(!durations.contains_key(&ResultKey::primary("hot-invocation")));
        assert_eq!(
            durations[&ResultKey::primary("hot-invocation-recovered")],
            vec![Duration::from_millis(7)]
        );
        assert_eq!(
            durations[&ResultKey::secondary("hot-worker-3-recovered")],
            vec![Duration::from_millis(7)]
        );
        assert_eq!(
            recorder.counts()[&ResultKey::primary("hot-invocation-retries")],
            vec![1]
        );
    }

    #[test]
    fn failure_messages_are_truncated_on_a_char_boundary() {
        let short = "x".repeat(MAX_FAILURE_MESSAGE_LEN);
        assert_eq!(failure_message(short.clone()), short);

        let long = format!(
            "{}é{}",
            "x".repeat(MAX_FAILURE_MESSAGE_LEN - 1),
            "y".repeat(10)
        );
        let truncated = failure_message(long.clone());
        assert!(truncated.starts_with(&"x".repeat(MAX_FAILURE_MESSAGE_LEN - 1)));
        assert!(truncated.ends_with(&format!("... ({} bytes total)", long.len())));
        assert!(!truncated.contains('é'));
    }
}
