use super::*;
use crate::config::BenchmarkCliParameters;
use clap::Parser;
use test_r::test;

struct FailingBenchmark(usize);

#[test]
async fn scheduled_invocation_and_promise_completion_keep_wire_error_evidence() {
    use golem_client::api::{AgentClient, AgentClientLive, WorkerClient, WorkerClientLive};
    use golem_client::model::{
        AgentInvocationMode, AgentInvocationRequest, CompleteParameters, ExternalSchemaValue,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    for promise in [false, true] {
        for status in [401, 403, 422, 409] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0; 8192];
                assert!(stream.read(&mut request).await.unwrap() > 0);
                let body = r#"{"code":"LIMIT_EXCEEDED","error":"monthly compute exhausted"}"#;
                stream.write_all(format!("HTTP/1.1 {status} Refused\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            });
            let context = golem_client::Context {
                client: reqwest_middleware::ClientBuilder::new(reqwest::Client::new()).build(),
                base_url: format!("http://{address}").parse().unwrap(),
                security_token: golem_client::Security::Empty,
            };
            let id = uuid::Uuid::nil();
            let (error, route) = if promise {
                let client = WorkerClientLive { context };
                let error = client
                    .complete_promise(
                        &id,
                        &id,
                        &CompleteParameters {
                            oplog_idx: 7,
                            fingerprint: id,
                            data: vec![13],
                        },
                    )
                    .await
                    .map_err(anyhow::Error::new)
                    .unwrap_err();
                (error, "complete-promise")
            } else {
                let client = AgentClientLive { context };
                let error = client
                    .invoke_agent(
                        &id,
                        "Waiter",
                        None,
                        &AgentInvocationRequest {
                            agent_id: None,
                            parameters: None,
                            method: "await_promise".into(),
                            method_parameters: ExternalSchemaValue::try_from(
                                golem_common::schema::SchemaValue::String("input".into()),
                            )
                            .unwrap(),
                            mode: AgentInvocationMode::Schedule,
                            schedule_at: None,
                            expected_fingerprint: None,
                        },
                    )
                    .await
                    .map_err(anyhow::Error::new)
                    .unwrap_err();
                (
                    error.context("Agent invocation failed"),
                    "Waiter/await_promise",
                )
            };
            server.await.unwrap();
            let expected = match status {
                401 | 403 => InvocationErrorClass::Invalid(InvalidReason::Authentication {
                    route: route.into(),
                    status,
                }),
                422 => InvocationErrorClass::Invalid(InvalidReason::Cap {
                    cap: "monthly compute exhausted".into(),
                }),
                _ => InvocationErrorClass::Failure,
            };
            assert_eq!(classify_client_error(&error, route), expected);
            if status == 409 {
                let failure = BenchmarkError::from_error(route, error);
                assert!(failure.message.contains("monthly compute exhausted"));
                if !promise {
                    assert!(failure.message.contains("Agent invocation failed"));
                }
            }
        }
    }
}

#[async_trait]
impl Benchmark for FailingBenchmark {
    type BenchmarkContext = Mutex<Vec<&'static str>>;
    type IterationContext = ();

    fn name() -> &'static str {
        "failing"
    }
    fn description() -> &'static str {
        "Exercises phase failures without services"
    }

    async fn create_benchmark_context(
        _: &TestMode,
        _: Level,
        _: usize,
        _: bool,
        _: bool,
    ) -> BenchmarkResultValue<Self::BenchmarkContext> {
        Err(BenchmarkError::new("setup-context", "context failed"))
    }
    async fn cleanup(_: Self::BenchmarkContext) -> BenchmarkResultValue {
        Ok(())
    }
    async fn create(_: &TestMode, config: RunConfig) -> BenchmarkResultValue<Self> {
        Ok(Self(config.size))
    }
    async fn setup_iteration(
        &self,
        context: &Self::BenchmarkContext,
        recorder: BenchmarkRecorder,
    ) -> BenchmarkResultValue<()> {
        context.lock().unwrap().push("setup");
        recorder.count(&ResultKey::primary("seeded-sessions"), 0);
        if self.0 == 0 {
            Err(BenchmarkError::new("setup", "setup failed"))
        } else {
            Ok(())
        }
    }
    async fn warmup(&self, context: &Self::BenchmarkContext, _: &()) -> BenchmarkResultValue {
        context.lock().unwrap().push("warmup");
        assert_ne!(self.0, 1, "warmup panicked");
        Ok(())
    }
    async fn run(
        &self,
        context: &Self::BenchmarkContext,
        _: &(),
        recorder: BenchmarkRecorder,
    ) -> BenchmarkResultValue {
        context.lock().unwrap().push("run");
        if self.0 == 4 || self.0 == 5 {
            let index = context
                .lock()
                .unwrap()
                .iter()
                .filter(|event| **event == "run")
                .count()
                - 1;
            if index == 1 {
                if self.0 == 5 {
                    return Err(BenchmarkError::invalid(
                        "run",
                        InvalidReason::Authentication {
                            route: "/anonymous".into(),
                            status: 403,
                        },
                    ));
                }
                return Err(BenchmarkError::new("run", "failed middle iteration"));
            }
            recorder.duration(
                &ResultKey::primary("complete"),
                Duration::from_millis(11 + 13 * index as u64),
            );
            return Ok(());
        }
        if self.0 == 2 {
            return Err(BenchmarkError::new("correctness", "wrong item"));
        }
        recorder.duration(&ResultKey::primary("complete"), Duration::from_millis(7));
        Ok(())
    }
    async fn cleanup_iteration(
        &self,
        context: &Self::BenchmarkContext,
        _: (),
        _: BenchmarkRecorder,
    ) -> BenchmarkResultValue {
        context.lock().unwrap().push("cleanup");
        if self.0 == 4 || self.0 == 5 {
            Ok(())
        } else {
            Err(BenchmarkError::new("cleanup", "cleanup failed"))
        }
    }
}

#[test]
async fn benchmark_phase_failures_skip_measurement_and_always_cleanup_context() {
    let params =
        BenchmarkCliParameters::parse_from(["benchmarks", "benchmark", "failing", "spawned"]);
    for (size, events, failures) in [
        (0, vec!["setup"], 1),
        (1, vec!["setup", "warmup", "cleanup"], 2),
        (2, vec!["setup", "warmup", "run", "cleanup"], 2),
        (3, vec!["setup", "warmup", "run", "cleanup"], 1),
    ] {
        let context = Mutex::new(Vec::new());
        let config = RunConfig {
            cluster_size: 1,
            size,
            length: 4,
            disable_compilation_cache: false,
        };
        let result = run_benchmark::<FailingBenchmark>(
            &context,
            params.benchmark_config.mode(),
            config,
            1,
            1,
            "1/1",
        )
        .await;
        assert_eq!(*context.lock().unwrap(), events);
        assert_eq!(result.failure_count(), failures);
        assert_eq!(result.duration_results.is_empty(), size != 3);
        assert_eq!(
            result.count_results[&ResultKey::primary("seeded-sessions")].all,
            vec![0]
        );
    }
}

#[test]
async fn benchmark_context_failure_is_a_result_and_deadlines_are_failures() {
    let params =
        BenchmarkCliParameters::parse_from(["benchmarks", "benchmark", "failing", "spawned"]);
    let item = BenchmarkSuiteItem {
        name: "failing".into(),
        version: 1,
        iterations: 1,
        partition: None,
        cluster_size: vec![1],
        size: vec![0],
        length: vec![4],
        disable_compilation_cache: None,
    };
    let result = FailingBenchmark::run_benchmark(
        params.benchmark_config.mode(),
        Level::WARN,
        &item,
        MeasurementEnvironment::for_mode(params.benchmark_config.mode()).unwrap(),
        true,
        true,
        true,
        false,
    )
    .await;
    assert_eq!(result.failure_count(), 1);
    assert!(result.results[0].duration_results.is_empty());
    let recorder = BenchmarkRecorder::new();
    let value = phase::<()>(
        &recorder,
        "cleanup",
        Duration::from_millis(1),
        std::future::pending(),
    )
    .await;
    assert!(value.is_none());
    assert_eq!(recorder.failures()[&ResultKey::primary("cleanup")].len(), 1);
}

#[test]
async fn three_iterations_preserve_failed_middle_position_and_cleanup() {
    let params =
        BenchmarkCliParameters::parse_from(["benchmarks", "benchmark", "failing", "spawned"]);
    let context = Mutex::new(Vec::new());
    let result = run_benchmark::<FailingBenchmark>(
        &context,
        params.benchmark_config.mode(),
        RunConfig {
            cluster_size: 1,
            size: 4,
            length: 3,
            disable_compilation_cache: false,
        },
        1,
        3,
        "1/1",
    )
    .await;
    assert_eq!(
        *context.lock().unwrap(),
        vec![
            "setup", "warmup", "run", "cleanup", "setup", "warmup", "run", "cleanup", "setup",
            "warmup", "run", "cleanup"
        ]
    );
    let parsed: BenchmarkRunResult =
        serde_json::from_str(&serde_json::to_string(&result).unwrap()).unwrap();
    let key = ResultKey::primary("complete");
    assert_eq!(
        parsed
            .iteration_results
            .iter()
            .map(|iteration| iteration.index)
            .collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
    assert_eq!(
        parsed.iteration_results[0].duration_samples[&key],
        vec![11.0]
    );
    assert!(parsed.iteration_results[1].duration_samples.is_empty());
    assert!(
        parsed.iteration_results[1]
            .failures
            .values()
            .flatten()
            .any(|message| message.contains("failed middle"))
    );
    assert_eq!(
        parsed.iteration_results[2].duration_samples[&key],
        vec![37.0]
    );
    assert_eq!(
        parsed.duration_results[&key].median,
        Duration::from_millis(24)
    );
    assert_eq!(parsed.failure_count(), 1);
}

#[test]
async fn invalid_middle_iteration_survives_later_success_and_primary_filtering() {
    let params =
        BenchmarkCliParameters::parse_from(["benchmarks", "benchmark", "failing", "spawned"]);
    let context = Mutex::new(Vec::new());
    let mut result = run_benchmark::<FailingBenchmark>(
        &context,
        params.benchmark_config.mode(),
        RunConfig {
            cluster_size: 1,
            size: 5,
            length: 3,
            disable_compilation_cache: false,
        },
        1,
        3,
        "1/1",
    )
    .await;
    result.keep_primary_only();
    let parsed: BenchmarkRunResult =
        serde_json::from_value(serde_json::to_value(result).unwrap()).unwrap();
    let reason = InvalidReason::Authentication {
        route: "/anonymous".into(),
        status: 403,
    };
    assert_eq!(parsed.invalid_reasons, vec![reason.clone()]);
    assert_eq!(parsed.iteration_results[1].invalid_reasons, vec![reason]);
    assert!(parsed.iteration_results[0].invalid_reasons.is_empty());
    assert!(parsed.iteration_results[2].invalid_reasons.is_empty());
    assert_eq!(
        parsed.iteration_results[2].duration_samples[&ResultKey::primary("complete")],
        vec![37.0]
    );
    assert_eq!(parsed.failure_count(), 0);
    assert_eq!(
        context
            .lock()
            .unwrap()
            .iter()
            .filter(|event| **event == "cleanup")
            .count(),
        3
    );
}
