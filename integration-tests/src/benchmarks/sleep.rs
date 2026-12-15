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

use crate::benchmarks::{cleanup_user_state, delete_workers, lookup_keyed_agents};
use async_trait::async_trait;
use futures_concurrency::future::Join;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::model::environment::EnvironmentId;
use golem_common::{agent_key, data_value};
use golem_test_framework::benchmark::languages::ALL_LANGUAGES;
use golem_test_framework::benchmark::{
    Benchmark, BenchmarkRecorder, BenchmarkResultValue, RunConfig,
};
use golem_test_framework::config::benchmark::TestMode;
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{BenchmarkTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use indoc::indoc;
use tracing::{Instrument, Level, info};

pub struct Sleep<const SDK: usize = 0> {
    config: RunConfig,
}

pub struct SleepBenchmarkContext {
    deps: BenchmarkTestDependencies,
}

pub struct SleepIterationContext {
    user: TestUserContext<BenchmarkTestDependencies>,
    component: ComponentDto,
    agent_ids: Vec<ParsedAgentKey>,
    env_id: EnvironmentId,
}

#[async_trait]
impl<const SDK: usize> Benchmark for Sleep<SDK> {
    type BenchmarkContext = SleepBenchmarkContext;
    type IterationContext = SleepIterationContext;

    fn name() -> &'static str {
        [
            "sleep",
            "sleep-ts",
            "sleep-effect",
            "sleep-scala",
            "sleep-moonbit",
            "sleep-go",
        ][SDK]
    }

    fn description() -> &'static str {
        indoc! {
            "Launch `size` workers and invoke a function on each in parallel that sleeps for `length` milliseconds.
            The result is the measured invocation time, which is affected by the amount of workers fitting in memory
            and also the scheduler that wakes them up.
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
        Ok(SleepBenchmarkContext {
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

    async fn cleanup(benchmark_context: Self::BenchmarkContext) -> BenchmarkResultValue {
        benchmark_context.deps.kill_all().await;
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
        let user = benchmark_context.deps.user().await.unwrap();
        let (_, env) = user.app_and_env().await.unwrap();

        info!("Registering component");
        let component = user
            .component(&env.id, ALL_LANGUAGES[SDK].fixture)
            .name(ALL_LANGUAGES[SDK].component)
            .store()
            .await
            .unwrap();

        let mut agent_ids = vec![];
        for n in 0..self.config.size {
            let agent_id = agent_key!(ALL_LANGUAGES[SDK].agent_type, format!("test-{n}"));
            agent_ids.push(agent_id);
        }

        Ok(SleepIterationContext {
            user,
            component,
            agent_ids,
            env_id: env.id,
        })
    }

    async fn warmup(
        &self,
        _benchmark_context: &Self::BenchmarkContext,
        context: &Self::IterationContext,
    ) -> BenchmarkResultValue {
        async {
            let result_futures = context
                .agent_ids
                .iter()
                .map(move |agent_id| async move {
                    let user_clone = context.user.clone();

                    crate::benchmarks::invoke_and_await_agent(
                        &BenchmarkRecorder::new(),
                        "",
                        None,
                        &user_clone,
                        &context.component,
                        agent_id,
                        "sleep",
                        data_value!(10u64),
                    )
                    .await
                })
                .collect::<Vec<_>>();
            futures::future::try_join_all(result_futures).await?;
            Ok(())
        }
        .instrument(tracing::info_span!(
            "warmup_sleep",
            worker_count = context.agent_ids.len()
        ))
        .await?;
        Ok(())
    }

    async fn run(
        &self,
        _benchmark_context: &Self::BenchmarkContext,
        context: &Self::IterationContext,
        recorder: BenchmarkRecorder,
    ) -> BenchmarkResultValue {
        let length = self.config.length as u64;
        let recorder = &recorder;
        let result_futures = context
            .agent_ids
            .iter()
            .enumerate()
            .map(move |(idx, agent_id)| async move {
                let user_clone = context.user.clone();

                crate::benchmarks::invoke_and_await_agent(
                    recorder,
                    "",
                    Some(idx),
                    &user_clone,
                    &context.component,
                    agent_id,
                    "sleep",
                    data_value!(length),
                )
                .await
            })
            .collect::<Vec<_>>();
        result_futures
            .join()
            .await
            .into_iter()
            .collect::<BenchmarkResultValue<Vec<_>>>()?;
        Ok(())
    }

    async fn cleanup_iteration(
        &self,
        _benchmark_context: &Self::BenchmarkContext,
        context: Self::IterationContext,
        recorder: BenchmarkRecorder,
    ) -> BenchmarkResultValue {
        let agent_ids =
            lookup_keyed_agents(&context.user, &context.component, &context.agent_ids).await;
        delete_workers(&context.user, &agent_ids, &recorder).await;
        cleanup_user_state(&context.user, &context.env_id, &recorder).await;
        Ok(())
    }
}
