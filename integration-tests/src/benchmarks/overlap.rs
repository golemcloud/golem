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
use golem_test_framework::benchmark::{
    Benchmark, BenchmarkRecorder, BenchmarkResultValue, RunConfig,
};
use golem_test_framework::config::benchmark::TestMode;
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{BenchmarkTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use indoc::indoc;
use tracing::{Level, info};

pub struct Overlap {
    config: RunConfig,
}

pub struct OverlapBenchmarkContext {
    deps: BenchmarkTestDependencies,
}

pub struct OverlapIterationContext {
    user: TestUserContext<BenchmarkTestDependencies>,
    component: ComponentDto,
    serial: ParsedAgentKey,
    overlapping: ParsedAgentKey,
    env_id: EnvironmentId,
}

impl OverlapIterationContext {
    /// Sends `size` calls of `wait(millis)` to one agent at once and waits for all of them.
    async fn call_at_once(
        &self,
        recorder: &BenchmarkRecorder,
        prefix: &str,
        agent: &ParsedAgentKey,
        size: usize,
        millis: u64,
    ) -> BenchmarkResultValue<Vec<crate::benchmarks::InvokeResult>> {
        (0..size)
            .map(|idx| async move {
                crate::benchmarks::invoke_and_await_agent(
                    recorder,
                    prefix,
                    Some(idx),
                    &self.user,
                    &self.component,
                    agent,
                    "wait",
                    data_value!(millis),
                )
                .await
            })
            .collect::<Vec<_>>()
            .join()
            .await
            .into_iter()
            .collect()
    }
}

#[async_trait]
impl Benchmark for Overlap {
    type BenchmarkContext = OverlapBenchmarkContext;
    type IterationContext = OverlapIterationContext;

    fn name() -> &'static str {
        "overlap"
    }

    fn description() -> &'static str {
        indoc! {
            "Send `size` calls at once to one serial agent, then to one agent that is not serial.
            Each call waits on a timer for `length` milliseconds. The serial agent runs the calls
            one after the other; the agent that is not serial runs them at the same time. The
            result is the measured invocation time of each call, recorded as `serial-` and
            `overlap-`.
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
        Ok(OverlapBenchmarkContext {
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
            .component(&env.id, "benchmark_agent_rust_release")
            .name("benchmark:agent-rust")
            .store()
            .await
            .unwrap();

        Ok(OverlapIterationContext {
            user,
            component,
            serial: agent_key!("RustSerialWaitAgent", "overlap"),
            overlapping: agent_key!("RustOverlapWaitAgent", "overlap"),
            env_id: env.id,
        })
    }

    async fn warmup(
        &self,
        _benchmark_context: &Self::BenchmarkContext,
        context: &Self::IterationContext,
    ) -> BenchmarkResultValue {
        let recorder = BenchmarkRecorder::new();
        context
            .call_at_once(&recorder, "", &context.serial, 1, 10)
            .await?;
        context
            .call_at_once(&recorder, "", &context.overlapping, 1, 10)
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
        for (prefix, agent) in [
            ("serial-", &context.serial),
            ("overlap-", &context.overlapping),
        ] {
            context
                .call_at_once(&recorder, prefix, agent, self.config.size, length)
                .await?;
        }
        Ok(())
    }

    async fn cleanup_iteration(
        &self,
        _benchmark_context: &Self::BenchmarkContext,
        context: Self::IterationContext,
        recorder: BenchmarkRecorder,
    ) -> BenchmarkResultValue {
        let agent_ids = lookup_keyed_agents(
            &context.user,
            &context.component,
            &[context.serial.clone(), context.overlapping.clone()],
        )
        .await;
        delete_workers(&context.user, &agent_ids, &recorder).await;
        cleanup_user_state(&context.user, &context.env_id, &recorder).await;
        Ok(())
    }
}
