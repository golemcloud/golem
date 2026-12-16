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

use crate::benchmarks::{InvokeResult, cleanup_user_state, delete_workers, lookup_keyed_agents};
use async_trait::async_trait;
use futures_concurrency::future::Join;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::model::environment::EnvironmentId;
use golem_common::schema::SchemaValue;
use golem_common::{agent_key, data_value};
use golem_test_framework::benchmark::languages::Sdk;
use golem_test_framework::benchmark::{
    Benchmark, BenchmarkError, BenchmarkRecorder, BenchmarkResultValue, ResultKey, RunConfig,
};
use golem_test_framework::config::benchmark::TestMode;
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{BenchmarkTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use std::time::{Duration, Instant};
use tracing::Level;

pub struct Streaming<const TOOL: bool, const SDK: usize = 0> {
    config: RunConfig,
}

pub struct StreamingContext {
    deps: BenchmarkTestDependencies,
}

pub struct IterationContext {
    user: TestUserContext<BenchmarkTestDependencies>,
    component: ComponentDto,
    agent_ids: Vec<ParsedAgentKey>,
    chunk_count: u32,
    env_id: EnvironmentId,
    recorder: BenchmarkRecorder,
}

#[async_trait]
impl<const TOOL: bool, const SDK: usize> Benchmark for Streaming<TOOL, SDK> {
    type BenchmarkContext = StreamingContext;
    type IterationContext = IterationContext;

    fn name() -> &'static str {
        Sdk::ALL[SDK].streaming_name(if TOOL { 0 } else { 1 })
    }

    fn description() -> &'static str {
        if TOOL {
            "Warm streaming tool stdout: outer invocation and guest-observed first chunk. size is concurrent callers; length is 4 KiB chunks. No cold-load or recovery measurement."
        } else {
            "Warm ordinary agent-to-agent streaming RPC: outer invocation and guest-observed first chunk. size is concurrent callers; length is 4 KiB chunks. A single-executor cluster measures local RPC; no cold-load or recovery measurement."
        }
    }

    async fn create_benchmark_context(
        mode: &TestMode,
        verbosity: Level,
        cluster_size: usize,
        disable_compilation_cache: bool,
        otlp: bool,
    ) -> BenchmarkResultValue<StreamingContext> {
        Ok(StreamingContext {
            deps: BenchmarkTestDependencies::new(
                mode,
                verbosity,
                cluster_size,
                disable_compilation_cache,
                otlp,
            )
            .await,
        })
    }

    async fn cleanup(context: StreamingContext) -> BenchmarkResultValue {
        context.deps.kill_all().await;
        Ok(())
    }

    async fn create(_mode: &TestMode, config: RunConfig) -> BenchmarkResultValue<Self> {
        Ok(Self { config })
    }

    async fn setup_iteration(
        &self,
        context: &StreamingContext,
        recorder: BenchmarkRecorder,
    ) -> BenchmarkResultValue<IterationContext> {
        let user = context
            .deps
            .user()
            .await
            .map_err(|error| BenchmarkError::new("setup-user", error))?;
        let (_, env) = user
            .app_and_env()
            .await
            .map_err(|error| BenchmarkError::new("setup-environment", error))?;
        let (component, caller) = if TOOL {
            let (fixture, name) = if SDK == 0 {
                (
                    "golem_it_tool_streaming_rust_caller_release",
                    "golem-it:tool-streaming-rust-caller",
                )
            } else {
                Sdk::ALL[SDK].streaming_fixture()
            };
            let component = user
                .component(&env.id, fixture)
                .name(name)
                .store()
                .await
                .map_err(|error| BenchmarkError::new("setup-caller-component", error))?;
            user.component(&env.id, "golem_it_tool_streaming_rust_provider_release")
                .name("golem-it:tool-streaming-rust-provider")
                .with_tool_agent_binding("streaming", "ToolStreamingCaller")
                .map_err(|error| BenchmarkError::new("setup-tool-binding", error))?
                .store()
                .await
                .map_err(|error| BenchmarkError::new("setup-provider-component", error))?;
            (component, "ToolStreamingCaller")
        } else {
            let (fixture, name) = Sdk::ALL[SDK].streaming_fixture();
            let component = user
                .component(&env.id, fixture)
                .name(name)
                .store()
                .await
                .map_err(|error| BenchmarkError::new("setup-rpc-component", error))?;
            (component, "StreamingRpcCaller")
        };
        let agent_ids = (0..self.config.size)
            .map(|index| agent_key!(caller, format!("streaming-{index}")))
            .collect();
        Ok(IterationContext {
            user,
            component,
            agent_ids,
            chunk_count: self.config.length.try_into().map_err(|error| {
                BenchmarkError::new("setup-parameters", format!("invalid chunk count: {error}"))
            })?,
            env_id: env.id,
            recorder,
        })
    }

    async fn warmup(
        &self,
        _context: &StreamingContext,
        iteration: &IterationContext,
    ) -> BenchmarkResultValue {
        let results = iteration
            .agent_ids
            .iter()
            .map(|agent_id| invoke_streaming_caller(iteration, agent_id))
            .collect::<Vec<_>>()
            .join()
            .await;

        for result in results {
            let result = result?;
            stream_result(&result.value, iteration.chunk_count)?;
        }
        Ok(())
    }

    async fn run(
        &self,
        _context: &StreamingContext,
        iteration: &IterationContext,
        recorder: BenchmarkRecorder,
    ) -> BenchmarkResultValue {
        let results = iteration
            .agent_ids
            .iter()
            .map(|agent_id| invoke_streaming_caller(iteration, agent_id))
            .collect::<Vec<_>>()
            .join()
            .await;

        for result in results {
            let result = result?;
            result.record(&recorder, "", Self::name());
            let (first, total) = stream_result(&result.value, iteration.chunk_count)?;
            recorder.duration(
                &ResultKey::primary("guest-time-to-first-chunk"),
                Duration::from_nanos(first),
            );
            recorder.duration(
                &ResultKey::secondary("guest-stream-total"),
                Duration::from_nanos(total),
            );
        }
        Ok(())
    }

    async fn cleanup_iteration(
        &self,
        _context: &StreamingContext,
        iteration: IterationContext,
        recorder: BenchmarkRecorder,
    ) -> BenchmarkResultValue {
        let ids =
            lookup_keyed_agents(&iteration.user, &iteration.component, &iteration.agent_ids).await;
        delete_workers(&iteration.user, &ids, &recorder).await;
        cleanup_user_state(&iteration.user, &iteration.env_id, &recorder).await;
        Ok(())
    }
}

async fn invoke_streaming_caller(
    iteration: &IterationContext,
    agent_id: &ParsedAgentKey,
) -> BenchmarkResultValue<InvokeResult> {
    // Measure the whole request, without retrying or discarding timed-out intervals.
    let started = Instant::now();
    let value = streaming_call(
        &iteration.recorder,
        iteration.user.invoke_and_await_agent(
            &iteration.component,
            agent_id,
            "benchmark_producer",
            data_value!(iteration.chunk_count, 4096_u32),
        ),
    )
    .await?;
    Ok(InvokeResult {
        accumulated_time: started.elapsed(),
        agent_id: Some(value.agent_id().clone()),
        value: value
            .into_return_value()
            .map(|value| vec![value])
            .unwrap_or_default(),
        retries: 0,
        timeouts: 0,
        failures: vec![],
    })
}

async fn streaming_call<T>(
    recorder: &BenchmarkRecorder,
    invocation: impl std::future::Future<Output = anyhow::Result<T>>,
) -> BenchmarkResultValue<T> {
    tokio::time::timeout(Duration::from_secs(600), invocation)
        .await
        .map_err(|_| {
            BenchmarkError::new(
                "stream-complete",
                "streaming benchmark exceeded its 10-minute deadline",
            )
        })?
        .map_err(|error| {
            let error = BenchmarkError::from_error("stream-complete", error);
            if let Some(reason) = &error.invalid_reason {
                recorder.invalidate(reason.clone());
            }
            error
        })
}

fn stream_result(value: &[SchemaValue], expected_chunks: u32) -> BenchmarkResultValue<(u64, u64)> {
    let [SchemaValue::Record { fields }] = value else {
        return Err(BenchmarkError::new(
            "stream-correctness",
            format!("expected one benchmark result record, got {value:?}"),
        ));
    };
    let [
        SchemaValue::U64(first),
        SchemaValue::U64(total),
        SchemaValue::U32(chunks),
    ] = fields.as_slice()
    else {
        return Err(BenchmarkError::new(
            "stream-correctness",
            format!("unexpected benchmark result fields: {fields:?}"),
        ));
    };
    if *chunks != expected_chunks {
        return Err(BenchmarkError::new(
            "stream-correctness",
            format!("expected {expected_chunks} chunks, got {chunks}"),
        ));
    }
    if *first > *total {
        return Err(BenchmarkError::new(
            "stream-correctness",
            "first chunk cannot arrive after completion",
        ));
    }
    Ok((*first, *total))
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_test_framework::benchmark::{BenchmarkRunResult, InvalidReason};
    use test_r::test;

    #[test]
    async fn streaming_invalidity_survives_earlier_failure_and_pending_sibling() {
        for pending in [false, true] {
            for status in [403, 422] {
                let recorder = BenchmarkRecorder::new();
                let body = serde_json::json!({
                    "code": "LIMIT_EXCEEDED",
                    "error": "monthly compute exhausted"
                });
                let error = if status == 403 {
                    golem_client::api::AgentError::Error403(serde_json::from_value(body).unwrap())
                } else {
                    golem_client::api::AgentError::Error422(serde_json::from_value(body).unwrap())
                };
                let batch = async {
                    let results = (
                        streaming_call(&recorder, async {
                            if pending {
                                std::future::pending::<()>().await;
                            }
                            Err::<(), _>(anyhow::anyhow!("ordinary failure"))
                        }),
                        streaming_call(&recorder, async {
                            Err::<(), _>(anyhow::Error::new(golem_client::Error::Item(error)))
                        }),
                    )
                        .join()
                        .await;
                    results.0?;
                    results.1
                };
                let result = tokio::time::timeout(Duration::from_millis(50), batch).await;
                if pending {
                    assert!(result.is_err());
                } else {
                    let error = result.unwrap().unwrap_err();
                    assert!(error.invalid_reason.is_none());
                    assert_eq!(error.message, "ordinary failure");
                }
                let mut run = BenchmarkRunResult::new(RunConfig {
                    cluster_size: 1,
                    size: 2,
                    length: 1,
                    disable_compilation_cache: false,
                });
                run.add_iteration(0, recorder.clone());
                let saved: BenchmarkRunResult =
                    serde_json::from_value(serde_json::to_value(run).unwrap()).unwrap();
                let expected = if status == 403 {
                    InvalidReason::Authentication {
                        route: "stream-complete".into(),
                        status,
                    }
                } else {
                    InvalidReason::Cap {
                        cap: "monthly compute exhausted".into(),
                    }
                };
                assert_eq!(saved.invalid_reasons, vec![expected]);
                // The same boundary runs in warmup, where no measurement samples belong.
                assert!(recorder.durations().is_empty());
            }
        }
    }
}
