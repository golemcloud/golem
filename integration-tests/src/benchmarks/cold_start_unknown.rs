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
    cleanup_account, cleanup_env_and_app, delete_workers, invoke_and_await_agent,
    lookup_keyed_agent,
};
use async_trait::async_trait;
use futures_concurrency::future::Join;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::model::environment::EnvironmentId;
use golem_common::{agent_key, data_value};
use golem_test_framework::benchmark::languages::{
    BenchmarkLanguage, LANGUAGE_GROUPS, RUST, SCALA, TYPESCRIPT,
};
use golem_test_framework::benchmark::{
    Benchmark, BenchmarkError, BenchmarkRecorder, BenchmarkResultValue, RunConfig,
};
use golem_test_framework::config::benchmark::TestMode;
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{BenchmarkTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use indoc::indoc;
use std::time::Duration;
use tracing::{Instrument, Level};

pub struct ColdStartUnknownSmall {
    config: RunConfig,
}
pub struct ColdStartUnknownMedium<const SDK: usize = 0> {
    config: RunConfig,
}

#[async_trait]
impl Benchmark for ColdStartUnknownSmall {
    type BenchmarkContext = ColdStartUnknownBenchmark;
    type IterationContext = IterationContext;

    fn name() -> &'static str {
        "cold-start-unknown-small"
    }

    fn description() -> &'static str {
        indoc! {
            "
            Benchmarks the first-time invocation of a component that have never been instantiated before.
            This variant uses a relatively small Rust agent component. The `size` parameter is the number of
            unique components, and `length` is the time in seconds _per component_ to wait for pre-compilation.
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
        Ok(ColdStartUnknownBenchmark::new(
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
        recorder: BenchmarkRecorder,
    ) -> BenchmarkResultValue<Self::IterationContext> {
        benchmark_context
            .setup_iteration(&self.config, &recorder)
            .await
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
impl<const SDK: usize> Benchmark for ColdStartUnknownMedium<SDK> {
    type BenchmarkContext = ColdStartUnknownBenchmark;
    type IterationContext = IterationContext;

    fn name() -> &'static str {
        [
            "cold-start-unknown-medium",
            "cold-start-unknown-effect",
            "cold-start-unknown-scala",
            "cold-start-unknown-moonbit",
            "cold-start-unknown-go",
        ][SDK]
    }

    fn description() -> &'static str {
        indoc! {
            "
                Benchmarks the first-time invocation of a component that have never been instantiated before.
                This variant uses a basic TypeScript agent component. The `size` parameter is the number of unique
                components, and `length` is the time in seconds _per component_ to wait for pre-compilation.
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
        Ok(ColdStartUnknownBenchmark::new(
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
            recorder.non_measurement(
                &"invocation".into(),
                golem_test_framework::benchmark::NonMeasurement::Invalid {
                    reason: error.to_string(),
                },
            );
            return Err(error.clone());
        }
        benchmark_context
            .setup_iteration(&self.config, &recorder)
            .await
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

pub struct IterationContext(Vec<IterationAccount>);

struct IterationAccount {
    user: TestUserContext<BenchmarkTestDependencies>,
    agents: Vec<(ComponentDto, ParsedAgentKey)>,
    env_ids: Vec<EnvironmentId>,
}

pub struct ColdStartUnknownBenchmark {
    language: &'static BenchmarkLanguage,
    deps: BenchmarkTestDependencies,
    validation: BenchmarkResultValue,
}

impl ColdStartUnknownBenchmark {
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

    pub async fn setup_iteration(
        &self,
        config: &RunConfig,
        recorder: &BenchmarkRecorder,
    ) -> BenchmarkResultValue<IterationContext> {
        // Do not charge the large Scala fixture's repeated uploads to the same account.
        let uploads_per_account = if self.language.fixture == SCALA.fixture {
            1
        } else {
            config.size.max(1)
        };
        let mut accounts = Vec::new();
        let result = async {
            for start in (0..config.size).step_by(uploads_per_account) {
                let user = self.deps.user().await?;
                accounts.push(IterationAccount {
                    user,
                    agents: Vec::new(),
                    env_ids: Vec::new(),
                });
                let account = accounts.last_mut().unwrap();
                for _ in start..(start + uploads_per_account).min(config.size) {
                    // Each environment can deploy only one agent type with this name.
                    let (_, env) = account.user.app_and_env().await?;
                    account.env_ids.push(env.id);
                    let component = account
                        .user
                        .component(&env.id, self.language.fixture)
                        .unique()
                        .store()
                        .await?;
                    account
                        .agents
                        .push((component, agent_key!(self.language.agent_type, "test")));
                }
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;

        if let Err(error) = result {
            self.cleanup_iteration(IterationContext(accounts), recorder.clone())
                .await;
            return Err(BenchmarkError::from_error("setup", error));
        }
        Ok(IterationContext(accounts))
    }

    pub async fn warmup(&self, config: &RunConfig) {
        if !config.disable_compilation_cache {
            let duration = Duration::from_secs(config.length as u64 * config.size as u64);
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
            .0
            .iter()
            .flat_map(|account| {
                account
                    .agents
                    .iter()
                    .map(move |agent| (&account.user, agent))
            })
            .enumerate()
            .map(move |(idx, (user, (component, agent_id)))| async move {
                invoke_and_await_agent(
                    recorder,
                    "",
                    Some(idx),
                    user,
                    component,
                    agent_id,
                    "echo",
                    data_value!("benchmark"),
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

    pub async fn cleanup_iteration(
        &self,
        iteration: IterationContext,
        recorder: BenchmarkRecorder,
    ) {
        for account in iteration.0 {
            let agent_ids = account
                .agents
                .iter()
                .map(|(component, key)| lookup_keyed_agent(&account.user, component, key))
                .collect::<Vec<_>>()
                .join()
                .await
                .into_iter()
                .filter_map(|result| result.ok())
                .collect::<Vec<_>>();
            delete_workers(&account.user, &agent_ids, &recorder).await;
            for env_id in &account.env_ids {
                cleanup_env_and_app(&account.user, env_id, &recorder).await;
            }
            cleanup_account(&account.user, &recorder).await;
        }
    }
}
