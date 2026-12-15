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

use crate::benchmarks::{
    cleanup_user_state, delete_workers, invoke_and_await_agent, lookup_keyed_agents,
};
use async_trait::async_trait;
use futures_concurrency::future::Join;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::model::environment::EnvironmentId;
use golem_common::{agent_key, data_value};
use golem_test_framework::benchmark::languages::{
    BenchmarkLanguage, LANGUAGE_GROUPS, RUST, TYPESCRIPT,
};
use golem_test_framework::benchmark::{
    Benchmark, BenchmarkRecorder, BenchmarkResultValue, RunConfig,
};
use golem_test_framework::config::benchmark::TestMode;
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{BenchmarkTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use indoc::indoc;
use std::time::Duration;
use tracing::{Instrument, Level};

pub struct LatencySmall {
    config: RunConfig,
}
pub struct LatencyMedium<const SDK: usize = 0> {
    config: RunConfig,
}

#[async_trait]
impl Benchmark for LatencySmall {
    type BenchmarkContext = LatencyBenchmark;
    type IterationContext = IterationContext;

    fn name() -> &'static str {
        "latency-small"
    }

    fn description() -> &'static str {
        indoc! {
            "Benchmarks both the cold and hot latency of a invoking a component that can potentially
            be swapped out of the executor's memory. This variant uses a small rust agent.
            The `size` parameter is the number of workers to create. The `length` parameter is the number
            of hot invocations to be done per worker (the first one is separately recorded as cold).
            "
        }
    }

    async fn create_benchmark_context(
        mode: &TestMode,
        verbosity: Level,
        cluster_size: usize,
        disable_compilation_cache: bool,
        otlp: bool,
    ) -> BenchmarkResultValue<Self::BenchmarkContext> {
        Ok(LatencyBenchmark::new(
            &RUST,
            mode,
            verbosity,
            cluster_size,
            disable_compilation_cache,
            otlp,
        )
        .await)
    }

    async fn cleanup(benchmark_context: Self::BenchmarkContext) -> BenchmarkResultValue {
        benchmark_context.cleanup().await;
        Ok(())
    }

    async fn create(_mode: &TestMode, config: RunConfig) -> BenchmarkResultValue<Self> {
        Ok(Self { config })
    }

    async fn setup_iteration(
        &self,
        benchmark_context: &Self::BenchmarkContext,
        _recorder: BenchmarkRecorder,
    ) -> BenchmarkResultValue<Self::IterationContext> {
        Ok(benchmark_context.setup_iteration(&self.config).await)
    }

    async fn warmup(
        &self,
        benchmark_context: &Self::BenchmarkContext,
        _context: &Self::IterationContext,
    ) -> BenchmarkResultValue {
        benchmark_context.warmup(&self.config).await;
        Ok(())
    }

    async fn run(
        &self,
        benchmark_context: &Self::BenchmarkContext,
        context: &Self::IterationContext,
        recorder: BenchmarkRecorder,
    ) -> BenchmarkResultValue {
        benchmark_context.run(context, recorder).await
    }

    async fn cleanup_iteration(
        &self,
        benchmark_context: &Self::BenchmarkContext,
        context: Self::IterationContext,
        recorder: BenchmarkRecorder,
    ) -> BenchmarkResultValue {
        benchmark_context.cleanup_iteration(context, recorder).await;
        Ok(())
    }
}

#[async_trait]
impl<const SDK: usize> Benchmark for LatencyMedium<SDK> {
    type BenchmarkContext = LatencyBenchmark;
    type IterationContext = IterationContext;

    fn name() -> &'static str {
        [
            "latency-medium",
            "latency-effect",
            "latency-scala",
            "latency-moonbit",
            "latency-go",
        ][SDK]
    }

    fn description() -> &'static str {
        indoc! {
            "Benchmarks both the cold and hot latency of a invoking a component that can potentially
            be swapped out of the executor's memory. This variant uses a simple TypeScript agent.
            The `size` parameter is the number of workers to create. The `length` parameter is the number
            of hot invocations to be done per worker (the first one is separately recorded as cold).
            "
        }
    }

    async fn create_benchmark_context(
        mode: &TestMode,
        verbosity: Level,
        cluster_size: usize,
        disable_compilation_cache: bool,
        otlp: bool,
    ) -> BenchmarkResultValue<Self::BenchmarkContext> {
        Ok(LatencyBenchmark::new(
            if SDK == 0 {
                &TYPESCRIPT
            } else {
                &LANGUAGE_GROUPS[SDK][0]
            },
            mode,
            verbosity,
            cluster_size,
            disable_compilation_cache,
            otlp,
        )
        .await)
    }

    async fn cleanup(benchmark_context: Self::BenchmarkContext) -> BenchmarkResultValue {
        benchmark_context.cleanup().await;
        Ok(())
    }

    async fn create(_mode: &TestMode, config: RunConfig) -> BenchmarkResultValue<Self> {
        Ok(Self { config })
    }

    async fn setup_iteration(
        &self,
        benchmark_context: &Self::BenchmarkContext,
        recorder: BenchmarkRecorder,
    ) -> BenchmarkResultValue<Self::IterationContext> {
        if let Err(error) = &benchmark_context.validation {
            for key in ["cold-invocation", "hot-invocation"] {
                recorder.non_measurement(
                    &key.into(),
                    golem_test_framework::benchmark::NonMeasurement::Invalid {
                        reason: error.to_string(),
                    },
                );
            }
            return Err(error.clone());
        }
        Ok(benchmark_context.setup_iteration(&self.config).await)
    }

    async fn warmup(
        &self,
        benchmark_context: &Self::BenchmarkContext,
        _context: &Self::IterationContext,
    ) -> BenchmarkResultValue {
        benchmark_context.warmup(&self.config).await;
        Ok(())
    }

    async fn run(
        &self,
        benchmark_context: &Self::BenchmarkContext,
        context: &Self::IterationContext,
        recorder: BenchmarkRecorder,
    ) -> BenchmarkResultValue {
        benchmark_context.run(context, recorder).await
    }

    async fn cleanup_iteration(
        &self,
        benchmark_context: &Self::BenchmarkContext,
        context: Self::IterationContext,
        recorder: BenchmarkRecorder,
    ) -> BenchmarkResultValue {
        benchmark_context.cleanup_iteration(context, recorder).await;
        Ok(())
    }
}

pub struct IterationContext {
    user: TestUserContext<BenchmarkTestDependencies>,
    component: ComponentDto,
    agent_ids: Vec<ParsedAgentKey>,
    length: usize,
    env_id: EnvironmentId,
}

pub struct LatencyBenchmark {
    language: &'static BenchmarkLanguage,
    deps: BenchmarkTestDependencies,
    validation: BenchmarkResultValue,
}

impl LatencyBenchmark {
    pub async fn new(
        language: &'static BenchmarkLanguage,
        mode: &TestMode,
        verbosity: Level,
        cluster_size: usize,
        disable_compilation_cache: bool,
        otlp: bool,
    ) -> Self {
        let validation =
            if language.fixture == RUST.fixture || language.fixture == TYPESCRIPT.fixture {
                Ok(())
            } else {
                crate::benchmarks::validate_sdk_component(
                    mode,
                    language,
                    verbosity,
                    disable_compilation_cache,
                    otlp,
                )
                .await
            };
        Self {
            language,
            validation,
            deps: BenchmarkTestDependencies::new(
                mode,
                verbosity,
                cluster_size,
                disable_compilation_cache,
                otlp,
            )
            .await,
        }
    }

    pub async fn cleanup(&self) {
        self.deps.kill_all().await
    }

    pub async fn setup_iteration(&self, config: &RunConfig) -> IterationContext {
        let user = self.deps.user().await.unwrap();
        let (_, env) = user.app_and_env().await.unwrap();

        let component = user
            .component(&env.id, self.language.fixture)
            .name(self.language.component)
            .store()
            .await
            .unwrap();

        let mut agent_ids = vec![];
        for n in 0..config.size {
            let agent_id = agent_key!(self.language.agent_type, format!("test-{n}"));
            agent_ids.push(agent_id);
        }

        IterationContext {
            user,
            component,
            agent_ids,
            length: config.length,
            env_id: env.id,
        }
    }

    pub async fn warmup(&self, config: &RunConfig) {
        if !config.disable_compilation_cache {
            let duration = Duration::from_secs(15);
            async {
                tokio::time::sleep(duration).await;
            }
            .instrument(tracing::info_span!(
                "wait_compilation_cache",
                duration_secs = duration.as_secs()
            ))
            .await;
        }
    }

    pub async fn run(
        &self,
        iteration: &IterationContext,
        recorder: BenchmarkRecorder,
    ) -> BenchmarkResultValue {
        let recorder = &recorder;
        let result_futures = iteration
            .agent_ids
            .iter()
            .enumerate()
            .map(move |(idx, agent_id)| async move {
                let user_clone = iteration.user.clone();

                let cold_result = invoke_and_await_agent(
                    recorder,
                    "cold-",
                    Some(idx),
                    &user_clone,
                    &iteration.component,
                    agent_id,
                    "echo",
                    data_value!("benchmark"),
                )
                .await?;

                let mut hot_results = vec![];
                for _ in 0..iteration.length {
                    let hot_result = invoke_and_await_agent(
                        recorder,
                        "hot-",
                        Some(idx),
                        &user_clone,
                        &iteration.component,
                        agent_id,
                        "echo",
                        data_value!("benchmark"),
                    )
                    .await?;
                    hot_results.push(hot_result);
                }

                Ok::<_, golem_test_framework::benchmark::BenchmarkError>((cold_result, hot_results))
            })
            .collect::<Vec<_>>();

        result_futures
            .join()
            .await
            .into_iter()
            .collect::<BenchmarkResultValue<Vec<_>>>()?;
        Ok(())
    }

    pub async fn cleanup_iteration(
        &self,
        iteration: IterationContext,
        recorder: BenchmarkRecorder,
    ) {
        let agent_ids =
            lookup_keyed_agents(&iteration.user, &iteration.component, &iteration.agent_ids).await;
        delete_workers(&iteration.user, &agent_ids, &recorder).await;
        cleanup_user_state(&iteration.user, &iteration.env_id, &recorder).await;
    }
}
