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

use clap::Parser;
use golem_client::api::RegistryServiceClient;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::application::{ApplicationCreation, ApplicationName};
use golem_common::model::environment::{EnvironmentCreation, EnvironmentName};
use golem_common::{agent_key, data_value};
use golem_test_framework::benchmark::{
    Benchmark, BenchmarkApi, BenchmarkArtifacts, BenchmarkConfig, BenchmarkRecorder,
    BenchmarkResult, BenchmarkRunner, BenchmarkSource, BenchmarkSuite, BenchmarkSuiteItem,
    BenchmarkSuiteResult, BenchmarkSuiteResultCollection, ChaosAction, ChaosScenarioArg,
    DensityAction, DensityAgentModeArg, DensityPromiseRuntimeArg, DensityPromiseTopologyArg,
    DensityPromiseWaiterPresenceArg, DensityScenarioArg, DensityScheduleTargetPatternArg,
    DensityScheduleTargetResidencyArg, DensitySectionArg, DensitySharingArg,
    DensitySnapshottingArg, MeasurementEnvironment, RunMetadata,
};
use golem_test_framework::config::benchmark::{TestMode, cloud_bench_run_id};
use golem_test_framework::config::{
    BenchmarkCliParameters, BenchmarkTestDependencies, TestDependencies,
};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use integration_tests::benchmarks::density::agent::{CellConfig, ExecutorProbe, Scenario};
use integration_tests::benchmarks::density::prep::{PrepManifest, run_prep};
use integration_tests::benchmarks::density::{
    AgentMode, ComponentSharing, DensitySection, PromiseRuntime, PromiseTopology,
    PromiseWaiterPresence,
};
use integration_tests::benchmarks::{
    self, cleanup_account, cleanup_user_state, delete_workers, invoke_and_await_agent,
    lookup_keyed_agent,
};
use integration_tests::chaos;
use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use tracing::{Level, debug, info, warn};

type BenchmarkRunFn = Box<
    dyn for<'a> Fn(
        &'a TestMode,
        Level,
        &'a BenchmarkSuiteItem,
        MeasurementEnvironment,
        bool,
        bool,
    ) -> Pin<Box<dyn Future<Output = BenchmarkResult> + 'a>>,
>;

type BenchmarkRegistry = BTreeMap<&'static str, BenchmarkRunFn>;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let file_limit_increase_result = rlimit::increase_nofile_limit(1000000);
    debug!(
        "File limit increase result: {:?}",
        file_limit_increase_result
    );

    let benchmarks_by_name = benchmark_registry();

    let params = BenchmarkCliParameters::parse_from(std::env::args_os());
    let sdk_selection = match &params.benchmark_config {
        BenchmarkConfig::Suite {
            sdk_date,
            full_matrix,
            ..
        } => sdk_date.map(|date| {
            golem_test_framework::benchmark::languages::SdkSelection::new(date, *full_matrix)
        }),
        _ => None,
    };
    golem_test_framework::benchmark::set_run_deadline(std::time::Duration::from_secs(
        params.run_deadline_secs,
    ));

    if let BenchmarkConfig::Suite {
        path,
        merge_partials,
        save_to_json,
        source_commit_sha,
        runner_id,
        ..
    } = &params.benchmark_config
        && !merge_partials.is_empty()
    {
        let suite: BenchmarkSuite =
            serde_yaml::from_str(&std::fs::read_to_string(path).expect("Failed to read suite"))
                .expect("Failed to parse suite");
        validate_benchmark_names(&benchmarks_by_name, &suite);
        let partials = merge_partials
            .iter()
            .map(|path| {
                let mut collection: BenchmarkSuiteResultCollection = serde_json::from_slice(
                    &std::fs::read(path).expect("Failed to read partial result"),
                )
                .expect("Invalid partial result");
                assert_eq!(
                    collection.runs.len(),
                    1,
                    "expected one run per partial result"
                );
                collection.runs.remove(0)
            })
            .collect();
        let merged =
            BenchmarkSuiteResult::merge_partials(&suite, params.benchmark_config.mode(), partials)
                .expect("Failed to merge partial results");
        anyhow::ensure!(
            merged.sdk_selection == sdk_selection,
            "unexpected SDK selection"
        );
        if let Some(commit) = source_commit_sha {
            assert_eq!(
                merged.source.as_ref().and_then(|s| s.commit_sha.as_ref()),
                Some(commit),
                "unexpected source commit"
            );
        }
        if let Some(runner) = runner_id {
            assert_eq!(
                merged.runner.as_ref().map(|r| &r.id),
                Some(runner),
                "unexpected runner"
            );
        }
        merged
            .save_to_json(
                save_to_json
                    .as_ref()
                    .expect("merge requires --save-to-json"),
            )
            .expect("Failed to save merged result");
        println!("{}", merged.view());
        if merged.failure_count() > 0 || merged.invalid_count() > 0 {
            std::process::exit(1);
        }
        return Ok(());
    }

    if let BenchmarkConfig::Suite {
        path,
        check_artifacts: true,
        ..
    } = &params.benchmark_config
    {
        let raw_suite = std::fs::read_to_string(path).expect("Failed to read benchmark suite");
        let suite: BenchmarkSuite =
            serde_yaml::from_str(&raw_suite).expect("Failed to parse benchmark suite");
        let suite = sdk_selection
            .as_ref()
            .map_or_else(|| suite.clone(), |selection| suite.select_sdks(selection));
        validate_benchmark_names(&benchmarks_by_name, &suite);
        check_suite_fixture_artifacts(params.benchmark_config.mode(), &suite)
            .expect("Missing benchmark suite component artifacts");
        println!("All benchmark suite component artifacts are present.");
        return Ok(());
    }

    let tracer_provider = BenchmarkTestDependencies::init_logging(&params);

    let failure_or_invalid_count = match &params.benchmark_config {
        BenchmarkConfig::Benchmark {
            name,
            version,
            iterations,
            cluster_size,
            size,
            length,
            disable_compilation_cache,
            ..
        } => {
            if let Some(f) = benchmarks_by_name.get(name.as_str()) {
                let environment = MeasurementEnvironment::for_mode(params.benchmark_config.mode())?;
                let item = BenchmarkSuiteItem {
                    name: name.clone(),
                    version: *version,
                    iterations: *iterations,
                    partition: None,
                    cluster_size: cluster_size.clone(),
                    size: size.clone(),
                    length: length.clone(),
                    disable_compilation_cache: Some(*disable_compilation_cache),
                };

                cloud_preflight_warmup(
                    params.benchmark_config.mode(),
                    params.service_verbosity(),
                    params.otlp,
                )
                .await;
                let mut result = f(
                    params.benchmark_config.mode(),
                    params.service_verbosity(),
                    &item,
                    environment,
                    params.primary_only,
                    params.otlp,
                )
                .await;
                // Attach the run_id to result metadata (cloud mode only).
                if let Some(run_id) = cloud_bench_run_id() {
                    result.run_id = Some(format!("bench-{run_id}"));
                }
                result.drop_zero_counts(params.retain_selected_zero_counts);
                if !params.retain_details {
                    result.drop_details();
                }
                if params.json {
                    let str = serde_json::to_string(&result)
                        .expect("Failed to serialize BenchmarkResult");
                    println!("{str}");
                } else {
                    println!("{}", result.view());
                }
                result.failure_count() + result.invalid_count() as u64
            } else {
                print_non_existing_benchmark(&benchmarks_by_name, name);
            }
        }
        BenchmarkConfig::Suite {
            path,
            partition,
            run_id,
            timestamp,
            save_to_json,
            add_to_json,
            runner_id,
            runner_label,
            source_repository,
            source_commit_sha,
            source_ref,
            ..
        } => {
            info!("Reading benchmark suite from {path:?}");
            let raw_suite = std::fs::read_to_string(path).expect("Failed to read benchmark suite");
            let suite: BenchmarkSuite =
                serde_yaml::from_str(&raw_suite).expect("Failed to parse benchmark suite");

            validate_benchmark_names(&benchmarks_by_name, &suite);

            let fingerprint = suite.fingerprint();
            let suite = sdk_selection
                .as_ref()
                .map_or_else(|| suite.clone(), |selection| suite.select_sdks(selection));
            let suite = if let Some(partition) = partition {
                suite
                    .select_partition(*partition)
                    .expect("Invalid suite partition")
            } else {
                suite
            };

            let mut environment = MeasurementEnvironment::for_mode(params.benchmark_config.mode())?;
            if !matches!(params.benchmark_config.mode(), TestMode::Spawned { .. })
                && let Some(runner_id) = runner_id
            {
                anyhow::ensure!(
                    runner_id == &environment.runner_id,
                    "--runner-id conflicts with remote measurement identity"
                );
            }
            if let Some(runner_id) = runner_id {
                environment.runner_id = runner_id.clone();
            }
            let source = BenchmarkSource {
                repository: source_repository.clone(),
                commit_sha: source_commit_sha.clone(),
                source_ref: source_ref.clone(),
            };
            if partition.is_some() {
                source.validate_publication()?;
            }

            // Pre-flight warmup runs after all names are validated.
            cloud_preflight_warmup(
                params.benchmark_config.mode(),
                params.service_verbosity(),
                params.otlp,
            )
            .await;

            let mut suite_result = BenchmarkSuiteResult::new(&suite.name);
            suite_result.sdk_selection = sdk_selection.clone();
            suite_result.suite_fingerprint = Some(fingerprint);
            suite_result.partitions = partition.iter().copied().collect();
            suite_result.run_id = run_id.clone();
            if let Some(timestamp) = timestamp {
                suite_result.timestamp = *timestamp;
            }
            suite_result.runner = runner_id.as_ref().map(|id| BenchmarkRunner {
                id: id.clone(),
                label: runner_label.clone(),
            });
            if source_repository.is_some() || source_commit_sha.is_some() || source_ref.is_some() {
                suite_result.source = Some(source);
            }
            suite_result.artifacts = Some(
                suite_artifacts(params.benchmark_config.mode(), &suite)
                    .expect("Failed to hash benchmark suite artifacts"),
            );
            for benchmark in suite.benchmarks {
                info!("Running {benchmark:?}");

                if let Some(f) = benchmarks_by_name.get(benchmark.name.as_str()) {
                    let mut result = f(
                        params.benchmark_config.mode(),
                        params.service_verbosity(),
                        &benchmark,
                        environment.clone(),
                        params.primary_only,
                        params.otlp,
                    )
                    .await;
                    result.drop_zero_counts(params.retain_selected_zero_counts);
                    suite_result.add(result);
                }
                // no else: we already validated all names above
            }

            // Attach the run_id and run_metadata to result metadata (cloud mode only).
            if let Some(run_id) = cloud_bench_run_id() {
                suite_result.run_id = Some(format!("bench-{run_id}"));

                // Read GOLEM_BENCH_* env vars set by the buildspec before invoking
                // the binary. Missing vars produce None rather than failing the run.
                let metadata = RunMetadata::from_env();
                if !metadata.is_empty() {
                    suite_result.run_metadata = Some(metadata);
                }
            }

            if let Some(path) = save_to_json {
                suite_result
                    .save_to_json(path)
                    .expect("Failed to save JSON result file");
            }
            if let Some(path) = add_to_json {
                suite_result
                    .add_to_json(path)
                    .expect("Failed to add to JSON result file");
            }

            if params.json {
                let str = serde_json::to_string(&suite_result)
                    .expect("Failed to serialize BenchmarkSuiteResult");
                println!("{str}");
            } else {
                println!("{}", suite_result.view());
            }
            suite_result.failure_count() + suite_result.invalid_count() as u64
        }
        BenchmarkConfig::Density {
            action,
            section,
            prep_manifest,
            scenario,
            agent_mode,
            sharing,
            snapshotting,
            active_fraction,
            prefill,
            ramp,
            schedule_target_residency,
            schedule_context_spans,
            schedule_target_pattern,
            schedule_rate_period_secs,
            promise_payload_size,
            promise_waiter_presence,
            promise_topology,
            promise_runtime,
            executor_pod_name,
            executor_namespace,
            save_to_json,
            ..
        } => {
            run_density(
                params.benchmark_config.mode(),
                params.service_verbosity(),
                params.otlp,
                *action,
                map_section(*section),
                prep_manifest,
                scenario.map(map_scenario),
                agent_mode.map(map_agent_mode),
                sharing.map(map_sharing),
                map_snapshotting(*snapshotting),
                *active_fraction,
                *prefill,
                ramp.clone(),
                schedule_target_residency.map(map_schedule_target_residency),
                *schedule_context_spans,
                schedule_target_pattern.map(map_schedule_target_pattern),
                *schedule_rate_period_secs,
                *promise_payload_size,
                promise_waiter_presence.map(map_promise_waiter_presence),
                promise_topology.map(map_promise_topology),
                promise_runtime.map(map_promise_runtime),
                executor_pod_name.clone(),
                executor_namespace.clone(),
                save_to_json.clone(),
                params.json,
            )
            .await?
        }
        BenchmarkConfig::Chaos {
            action,
            scenario,
            suite,
            prep_manifest,
            signal_dir,
            save_to_json,
            save_history_to_json,
            allow_disabled,
            ..
        } => {
            run_chaos(
                params.benchmark_config.mode(),
                params.service_verbosity(),
                params.otlp,
                *action,
                *scenario,
                suite.clone(),
                prep_manifest,
                signal_dir.clone(),
                save_to_json.clone(),
                save_history_to_json.clone(),
                *allow_disabled,
            )
            .await;
            0
        }
    };

    if let Some(provider) = tracer_provider {
        let _ = provider.shutdown();
    }

    // The results are already written and printed at this point, so failing
    // the process loses nothing: it only makes a run with failures or invalidity
    // visible to whatever scheduled it (the daily CI workflow goes red).
    if failure_or_invalid_count > 0 {
        eprintln!(
            "Benchmark recorded failures or invalid configurations; \
             see the FAILURES and INVALID sections above. Exiting with status 1."
        );
        std::process::exit(1);
    }
    Ok(())
}

fn benchmark_registry() -> BenchmarkRegistry {
    let mut benchmarks_by_name: BenchmarkRegistry = BTreeMap::new();
    benchmarks_by_name.insert(
        "cold-start-unknown-small",
        Box::new(run_benchmark::<benchmarks::cold_start_unknown::ColdStartUnknownSmall>),
    );
    benchmarks_by_name.insert(
        "cold-start-unknown-medium",
        Box::new(run_benchmark::<benchmarks::cold_start_unknown::ColdStartUnknownMedium>),
    );
    benchmarks_by_name.insert(
        "latency-small",
        Box::new(run_benchmark::<benchmarks::latency::LatencySmall>),
    );
    benchmarks_by_name.insert(
        "latency-medium",
        Box::new(run_benchmark::<benchmarks::latency::LatencyMedium>),
    );
    benchmarks_by_name.insert(
        "mcp-latency",
        Box::new(run_benchmark::<benchmarks::mcp_latency::McpLatency>),
    );
    benchmarks_by_name.insert("sleep", Box::new(run_benchmark::<benchmarks::sleep::Sleep>));
    benchmarks_by_name.insert(
        "overlap",
        Box::new(run_benchmark::<benchmarks::overlap::Overlap>),
    );
    benchmarks_by_name.insert(
        "durability-overhead",
        Box::new(run_benchmark::<benchmarks::durability_overhead::DurabilityOverhead>),
    );
    benchmarks_by_name.insert(
        "idempotency-key-lookup",
        Box::new(run_benchmark::<benchmarks::idempotency_key::IdempotencyKeyLookup>),
    );
    benchmarks_by_name.insert(
        "throughput-echo",
        Box::new(run_benchmark::<benchmarks::throughput::ThroughputEcho<false>>),
    );
    benchmarks_by_name.insert(
        "throughput-echo-aggregate",
        Box::new(run_benchmark::<benchmarks::throughput::ThroughputEcho<true>>),
    );
    benchmarks_by_name.insert(
        "throughput-large-input",
        Box::new(run_benchmark::<benchmarks::throughput::ThroughputLargeInput<false>>),
    );
    benchmarks_by_name.insert(
        "throughput-large-input-aggregate",
        Box::new(run_benchmark::<benchmarks::throughput::ThroughputLargeInput<true>>),
    );
    benchmarks_by_name.insert(
        "throughput-large-input-effect",
        Box::new(run_benchmark::<benchmarks::throughput_effect::ThroughputLargeInputEffect>),
    );
    benchmarks_by_name.insert(
        "throughput-cpu-intensive",
        Box::new(run_benchmark::<benchmarks::throughput::ThroughputCpuIntensive<false>>),
    );
    benchmarks_by_name.insert(
        "throughput-cpu-intensive-aggregate",
        Box::new(run_benchmark::<benchmarks::throughput::ThroughputCpuIntensive<true>>),
    );
    benchmarks_by_name.insert(
        "streaming-tool",
        Box::new(run_benchmark::<benchmarks::streaming::Streaming<true>>),
    );
    benchmarks_by_name.insert(
        "streaming-rpc",
        Box::new(run_benchmark::<benchmarks::streaming::Streaming<false>>),
    );
    benchmarks_by_name.insert(
        "streaming-rpc-history",
        Box::new(run_benchmark::<benchmarks::streaming_history::StreamingRpcHistory>),
    );
    benchmarks_by_name.insert(
        "streaming-rpc-cold-indexed",
        Box::new(run_benchmark::<benchmarks::streaming_history::StreamingRpcColdIndexed>),
    );
    benchmarks_by_name.insert(
        "streaming-rpc-reconnect",
        Box::new(run_benchmark::<benchmarks::streaming_recovery::StreamingRpcReconnect>),
    );
    benchmarks_by_name.insert(
        "streaming-rpc-recovery",
        Box::new(run_benchmark::<benchmarks::streaming_recovery::StreamingRpcRecovery>),
    );
    benchmarks_by_name.insert(
        "streaming-rpc-recovery-siblings",
        Box::new(run_benchmark::<benchmarks::streaming_recovery::StreamingRpcRecoverySiblings>),
    );
    benchmarks_by_name.insert(
        "streaming-rpc-recovery-nested",
        Box::new(run_benchmark::<benchmarks::streaming_recovery::StreamingRpcRecoveryNested>),
    );
    register_sdk_benchmarks::<1>(&mut benchmarks_by_name);
    register_sdk_benchmarks::<2>(&mut benchmarks_by_name);
    register_sdk_benchmarks::<3>(&mut benchmarks_by_name);
    register_sdk_benchmarks::<4>(&mut benchmarks_by_name);
    register_lifecycle_benchmarks::<1>(&mut benchmarks_by_name);
    register_lifecycle_benchmarks::<2>(&mut benchmarks_by_name);
    register_lifecycle_benchmarks::<3>(&mut benchmarks_by_name);
    register_lifecycle_benchmarks::<4>(&mut benchmarks_by_name);
    register_lifecycle_benchmarks::<5>(&mut benchmarks_by_name);
    register_streaming_benchmarks::<1>(&mut benchmarks_by_name);
    register_streaming_benchmarks::<2>(&mut benchmarks_by_name);
    register_streaming_benchmarks::<3>(&mut benchmarks_by_name);
    register_streaming_benchmarks::<4>(&mut benchmarks_by_name);
    register_streaming_benchmarks::<5>(&mut benchmarks_by_name);
    register_agent_recovery_benchmarks(&mut benchmarks_by_name);
    benchmarks_by_name
}

fn register_agent_recovery_benchmarks(registry: &mut BenchmarkRegistry) {
    use benchmarks::lifecycle::{Lifecycle, LifecycleCase, LifecycleKind, RecoverySource};
    use golem_test_framework::benchmark::languages::Sdk;

    macro_rules! case {
        ($name:expr, $sdk:ident, $kind:expr) => {{
            struct Case;
            impl LifecycleCase for Case {
                const NAME: &'static str = $name;
                const SDK: Sdk = Sdk::$sdk;
                const KIND: LifecycleKind = $kind;
            }
            register::<Lifecycle<Case>>(registry);
        }};
    }
    macro_rules! recovery {
        ($source:ident, $label:literal, $sdk:ident, $suffix:literal) => {
            recovery!($source, $label, $sdk, $suffix;
                (100, 1024), (1000, 1024), (10000, 1024), (1000, 1048576), (1000, 16777216)
            );
        };
        ($source:ident, $label:literal, $sdk:ident, $suffix:literal; $(($length:literal, $size:literal)),+) => {
            $(case!(
                concat!("recovery-restart-", $label, "-oplog", stringify!($length), "-state", stringify!($size), "-", $suffix),
                $sdk,
                LifecycleKind::Restart(RecoverySource::$source, $length, $size)
            );)+
            case!(
                concat!("recovery-unload-", $label, "-oplog1000-state1024-", $suffix),
                $sdk,
                LifecycleKind::Unload(RecoverySource::$source)
            );
        };
    }
    macro_rules! sdk {
        ($sdk:ident, $suffix:literal) => {
            recovery!(Replay, "replay", $sdk, $suffix);
            recovery!(App, "app", $sdk, $suffix);
            recovery!(Filesystem, "filesystem", $sdk, $suffix);
            case!(
                concat!("warm-start-", $suffix),
                $sdk,
                LifecycleKind::WarmStart
            );
            case!(
                concat!("deploy-api-cached-", $suffix),
                $sdk,
                LifecycleKind::CachedDeploy
            );
        };
    }
    sdk!(Rust, "rust");
    sdk!(TypeScript, "ts");
    sdk!(Effect, "effect");
    sdk!(Scala, "scala");
    sdk!(MoonBit, "moonbit");
    sdk!(Go, "go");
}

fn register<B: Benchmark + 'static>(registry: &mut BenchmarkRegistry) {
    assert!(
        registry
            .insert(B::name(), Box::new(run_benchmark::<B>))
            .is_none()
    );
}

fn register_streaming_benchmarks<const SDK: usize>(registry: &mut BenchmarkRegistry) {
    register::<benchmarks::streaming::Streaming<true, SDK>>(registry);
    register::<benchmarks::streaming::Streaming<false, SDK>>(registry);
    register::<benchmarks::streaming_history::StreamingRpcHistory<SDK>>(registry);
    register::<benchmarks::streaming_history::StreamingRpcColdIndexed<SDK>>(registry);
    register::<benchmarks::streaming_recovery::StreamingRecovery<0, SDK>>(registry);
    register::<benchmarks::streaming_recovery::StreamingRecovery<1, SDK>>(registry);
    register::<benchmarks::streaming_recovery::StreamingRecovery<2, SDK>>(registry);
    register::<benchmarks::streaming_recovery::StreamingRecovery<3, SDK>>(registry);
}

fn register_lifecycle_benchmarks<const SDK: usize>(registry: &mut BenchmarkRegistry) {
    registry.insert(
        benchmarks::sleep::Sleep::<SDK>::name(),
        Box::new(run_benchmark::<benchmarks::sleep::Sleep<SDK>>),
    );
    registry.insert(
        benchmarks::durability_overhead::DurabilityOverhead::<SDK>::name(),
        Box::new(run_benchmark::<benchmarks::durability_overhead::DurabilityOverhead<SDK>>),
    );
}

fn register_sdk_benchmarks<const SDK: usize>(registry: &mut BenchmarkRegistry) {
    register::<benchmarks::cold_start_unknown::ColdStartUnknownMedium<SDK>>(registry);
    register::<benchmarks::latency::LatencyMedium<SDK>>(registry);
    register::<benchmarks::throughput::ThroughputEcho<false, SDK>>(registry);
    register::<benchmarks::throughput::ThroughputEcho<true, SDK>>(registry);
    // Effect's original dedicated large-input entry keeps its measurement contract.
    if SDK != 1 {
        register::<benchmarks::throughput::ThroughputLargeInput<false, SDK>>(registry);
    }
    register::<benchmarks::throughput::ThroughputLargeInput<true, SDK>>(registry);
    register::<benchmarks::throughput::ThroughputCpuIntensive<false, SDK>>(registry);
    register::<benchmarks::throughput::ThroughputCpuIntensive<true, SDK>>(registry);
}

fn run_benchmark<'a, B: Benchmark>(
    mode: &'a TestMode,
    verbosity: Level,
    item: &'a BenchmarkSuiteItem,
    environment: MeasurementEnvironment,
    primary_only: bool,
    otlp: bool,
) -> Pin<Box<dyn Future<Output = BenchmarkResult> + 'a>> {
    Box::pin(B::run_benchmark(
        mode,
        verbosity,
        item,
        environment,
        primary_only,
        true,
        true,
        otlp,
    ))
}

fn suite_artifacts(mode: &TestMode, suite: &BenchmarkSuite) -> anyhow::Result<BenchmarkArtifacts> {
    let component_directory = component_directory(mode);

    let fixtures = suite
        .fixture_names()
        .into_iter()
        .map(|name| {
            let path = component_directory.join(format!("{name}.wasm"));
            (name.to_string(), path)
        })
        .collect();

    let mut services = BTreeMap::new();
    if let TestMode::Spawned {
        workspace_root,
        build_target,
        ..
    } = mode
    {
        let build_root = Path::new(workspace_root).join(build_target);
        for (name, executable) in BenchmarkArtifacts::SERVICE_EXECUTABLES {
            services.insert(name.to_string(), build_root.join(executable));
        }
    }

    BenchmarkArtifacts::collect(&std::env::current_exe()?, &services, &fixtures)
}

fn component_directory(mode: &TestMode) -> PathBuf {
    match mode {
        TestMode::Spawned {
            workspace_root,
            component_directory,
            ..
        } => Path::new(workspace_root).join(component_directory),
        TestMode::Provided {
            component_directory,
            ..
        }
        | TestMode::Cloud {
            component_directory,
            ..
        } => PathBuf::from(component_directory),
    }
}

fn check_suite_fixture_artifacts(mode: &TestMode, suite: &BenchmarkSuite) -> anyhow::Result<()> {
    let component_directory = component_directory(mode);
    for name in suite.fixture_names() {
        let path = component_directory.join(format!("{name}.wasm"));
        let metadata = std::fs::metadata(&path)
            .map_err(|error| anyhow::anyhow!("{}: {error}", path.display()))?;
        if !metadata.is_file() || metadata.len() == 0 {
            anyhow::bail!("{} is not a non-empty file", path.display());
        }
    }
    Ok(())
}

fn validate_benchmark_names(registry: &BenchmarkRegistry, suite: &BenchmarkSuite) {
    if let Err(error) = suite.validate_entry_names() {
        eprintln!("Invalid benchmark suite: {error}");
        std::process::exit(1);
    }
    // Validate every benchmark name up-front so a typo exits immediately
    // without running warmup or any prior benchmark.
    for benchmark in &suite.benchmarks {
        if !registry.contains_key(benchmark.name.as_str()) {
            print_non_existing_benchmark(registry, &benchmark.name);
        }
    }
}

fn print_non_existing_benchmark(benchmarks_by_name: &BenchmarkRegistry, name: &String) -> ! {
    eprintln!("Non-existing benchmark: {name}");
    eprintln!(
        "Use one of: {}",
        benchmarks_by_name
            .keys()
            .cloned()
            .collect::<Vec<_>>()
            .join(", ")
    );
    std::process::exit(1);
}

// ── Pre-flight warmup constants ───────────────────────────────────────────────

/// WASM file name (without `.wasm`) of the component used for warmup
/// invocations.  Must be present in `--component-directory`.
const WARMUP_COMPONENT_WASM: &str = "benchmark_agent_rust_release";
/// Registry display name for the warmup component.
const WARMUP_COMPONENT_NAME: &str = "benchmark:agent-rust";
/// Agent type whose `echo` method is invoked during warmup.
const WARMUP_AGENT_TYPE: &str = "RustBenchmarkAgent";
/// Instance ID of the throwaway warmup agent.
const WARMUP_AGENT_INSTANCE: &str = "warmup";
/// Total wall-clock budget for the 50 warmup invocations.  If the budget
/// fires (e.g. the platform is slow to cold-start on the first invocation)
/// a warning is logged and the benchmark continues — warmup is best-effort.
const WARMUP_BUDGET: std::time::Duration = std::time::Duration::from_secs(180);

/// Pre-flight warmup for cloud mode. Runs once at suite/benchmark start;
/// is a no-op for all non-cloud modes.
///
/// Executes 50 throwaway `invoke_and_await_agent` calls against a short-lived
/// user/env/component. Each call exercises the full stack:
/// gateway → registry-service (component lookup) → worker-service
/// → worker-executor, warming NLB target-group routing and HTTP/2 sessions at
/// every hop so they don't contaminate the first measured iteration.
///
/// The entire invocation phase is bounded by a 3-minute timeout. If the
/// timeout fires (e.g. because of a gateway routing issue on the first cold
/// start), a warning is logged and the benchmark continues — warm-up is
/// best-effort.
///
/// If uploading the warmup component fails (e.g. the file is absent from the
/// component directory), a warning is logged and the agent-invocation phase
/// is skipped; the throwaway account is still cleaned up.
async fn cloud_preflight_warmup(mode: &TestMode, verbosity: Level, otlp: bool) {
    if !matches!(mode, TestMode::Cloud { .. }) {
        return;
    }

    info!("Pre-flight warmup: creating throwaway user/env/component (50 invocations)...");

    let recorder = BenchmarkRecorder::new();
    let deps = BenchmarkTestDependencies::new(mode, verbosity, 0, false, otlp).await;

    let user = match deps.user().await {
        Ok(u) => u,
        Err(e) => {
            warn!("Pre-flight warmup: failed to create user (skipping): {e:?}");
            deps.kill_all().await;
            return;
        }
    };

    let registry_client = user.registry_service_client().await;
    let prefix = user.deps.bench_name_prefix().unwrap_or_default();

    let app = match registry_client
        .create_application(
            &user.account_id.0,
            &ApplicationCreation {
                name: ApplicationName(format!("{prefix}app-warmup")),
            },
        )
        .await
    {
        Ok(a) => a,
        Err(e) => {
            warn!("Pre-flight warmup: failed to create app (skipping): {e:?}");
            cleanup_account(&user, &recorder).await;
            deps.kill_all().await;
            return;
        }
    };

    let env = match registry_client
        .create_environment(
            &app.id.0,
            &EnvironmentCreation {
                name: EnvironmentName(format!("{prefix}env-warmup")),
                compatibility_check: false,
                tool_compatibility_mode: Default::default(),
                version_check: false,
                security_overrides: false,
            },
        )
        .await
    {
        Ok(e) => e,
        Err(e) => {
            warn!("Pre-flight warmup: failed to create env (skipping): {e:?}");
            // delete app explicitly before account (cascading delete is incomplete)
            if let Err(del_err) = registry_client
                .delete_application(&app.id.0, app.revision.into())
                .await
            {
                warn!(
                    "Pre-flight warmup: failed to delete app {} after env-creation \
                     failure (best-effort, app may be orphaned): {del_err:?}",
                    app.id.0
                );
            }
            cleanup_account(&user, &recorder).await;
            deps.kill_all().await;
            return;
        }
    };

    let component = match user
        .component(&env.id, WARMUP_COMPONENT_WASM)
        .name(WARMUP_COMPONENT_NAME)
        .store()
        .await
    {
        Ok(c) => c,
        Err(e) => {
            warn!(
                "Pre-flight warmup: failed to upload warmup component \
                 ({WARMUP_COMPONENT_WASM}.wasm) — ensure it exists in the \
                 component directory: {e:?}"
            );
            cleanup_user_state(&user, &env.id, &recorder).await;
            deps.kill_all().await;
            return;
        }
    };

    let warmup_agent: ParsedAgentKey = agent_key!(WARMUP_AGENT_TYPE, WARMUP_AGENT_INSTANCE);

    // Bound the 50 invocations with a total wall-clock budget.
    let invoke_result = tokio::time::timeout(WARMUP_BUDGET, async {
        for i in 0..50usize {
            let result = invoke_and_await_agent(
                &recorder,
                "",
                None,
                &user,
                &component,
                &warmup_agent,
                "echo",
                data_value!("warmup"),
            )
            .await;
            let result = match result {
                Ok(result) => result,
                Err(error) => {
                    warn!("Pre-flight warmup invocation failed: {error}");
                    break;
                }
            };
            info!(
                "Pre-flight warmup invocation {}/50: {}ms",
                i + 1,
                result.accumulated_time.as_millis()
            );
        }
    })
    .await;

    if invoke_result.is_err() {
        warn!(
            "Pre-flight warmup: invocation phase timed out after {}s (continuing anyway)",
            WARMUP_BUDGET.as_secs()
        );
    }

    if let Ok(worker_id) = lookup_keyed_agent(&user, &component, &warmup_agent).await {
        delete_workers(&user, &[worker_id], &recorder).await;
    }
    cleanup_user_state(&user, &env.id, &recorder).await;
    deps.kill_all().await;

    info!("Cloud pre-flight warmup complete.");
}

// ── Density subcommand handling ───────────────────────────────────────────────

fn map_section(arg: DensitySectionArg) -> DensitySection {
    match arg {
        DensitySectionArg::Agent => DensitySection::Agent,
        DensitySectionArg::Schedule => DensitySection::Schedule,
        DensitySectionArg::Promise => DensitySection::Promise,
    }
}

fn map_scenario(arg: DensityScenarioArg) -> Scenario {
    match arg {
        DensityScenarioArg::CreateOnly => Scenario::CreateOnly,
        DensityScenarioArg::CreateWithActive => Scenario::CreateWithActiveFraction,
        DensityScenarioArg::ConcurrentActive => Scenario::ConcurrentActive,
        DensityScenarioArg::ResumeUnderSaturation => Scenario::ResumeUnderSaturation,
    }
}

fn map_agent_mode(arg: DensityAgentModeArg) -> AgentMode {
    match arg {
        DensityAgentModeArg::Durable => AgentMode::Durable,
        DensityAgentModeArg::Ephemeral => AgentMode::Ephemeral,
    }
}

fn map_sharing(arg: DensitySharingArg) -> ComponentSharing {
    match arg {
        DensitySharingArg::Shared => ComponentSharing::Shared,
        DensitySharingArg::PerAgent => ComponentSharing::PerAgent,
    }
}

fn map_snapshotting(arg: DensitySnapshottingArg) -> bool {
    match arg {
        DensitySnapshottingArg::Disabled => false,
        DensitySnapshottingArg::Enabled => true,
    }
}

fn map_schedule_target_residency(
    arg: DensityScheduleTargetResidencyArg,
) -> integration_tests::benchmarks::density::ScheduleTargetResidency {
    match arg {
        DensityScheduleTargetResidencyArg::Warm => {
            integration_tests::benchmarks::density::ScheduleTargetResidency::Warm
        }
        DensityScheduleTargetResidencyArg::Cold => {
            integration_tests::benchmarks::density::ScheduleTargetResidency::Cold
        }
    }
}

fn map_schedule_target_pattern(
    arg: DensityScheduleTargetPatternArg,
) -> integration_tests::benchmarks::density::ScheduleTargetPattern {
    match arg {
        DensityScheduleTargetPatternArg::Spread => {
            integration_tests::benchmarks::density::ScheduleTargetPattern::Spread
        }
        DensityScheduleTargetPatternArg::Realistic => {
            integration_tests::benchmarks::density::ScheduleTargetPattern::Realistic
        }
    }
}

fn map_promise_waiter_presence(arg: DensityPromiseWaiterPresenceArg) -> PromiseWaiterPresence {
    match arg {
        DensityPromiseWaiterPresenceArg::Cold => PromiseWaiterPresence::Cold,
        DensityPromiseWaiterPresenceArg::Warm => PromiseWaiterPresence::Warm,
        DensityPromiseWaiterPresenceArg::Mixed => PromiseWaiterPresence::Mixed,
    }
}

fn map_promise_topology(arg: DensityPromiseTopologyArg) -> PromiseTopology {
    match arg {
        DensityPromiseTopologyArg::OnePod => PromiseTopology::OnePod,
        DensityPromiseTopologyArg::TwoPod => PromiseTopology::TwoPod,
    }
}

fn map_promise_runtime(arg: DensityPromiseRuntimeArg) -> PromiseRuntime {
    match arg {
        DensityPromiseRuntimeArg::Rust => PromiseRuntime::Rust,
        DensityPromiseRuntimeArg::Ts => PromiseRuntime::Ts,
    }
}

/// Runs one density action: either the one-time prep (writing the manifest) or
/// a single cell (using a previously-written manifest).
#[allow(clippy::too_many_arguments)]
async fn run_density(
    mode: &TestMode,
    verbosity: Level,
    otlp: bool,
    action: DensityAction,
    section: DensitySection,
    prep_manifest_path: &std::path::Path,
    scenario: Option<Scenario>,
    agent_mode: Option<AgentMode>,
    sharing: Option<ComponentSharing>,
    snapshotting: bool,
    active_fraction: Option<u32>,
    prefill: Option<u32>,
    ramp: Option<Vec<u32>>,
    schedule_target_residency: Option<
        integration_tests::benchmarks::density::ScheduleTargetResidency,
    >,
    schedule_context_spans: Option<u32>,
    schedule_target_pattern: Option<integration_tests::benchmarks::density::ScheduleTargetPattern>,
    schedule_rate_period_secs: Option<u64>,
    promise_payload_size: Option<usize>,
    promise_waiter_presence: Option<PromiseWaiterPresence>,
    promise_topology: Option<PromiseTopology>,
    promise_runtime: Option<PromiseRuntime>,
    executor_pod_name: Option<String>,
    executor_namespace: String,
    save_to_json: Option<std::path::PathBuf>,
    json: bool,
) -> anyhow::Result<u64> {
    anyhow::ensure!(
        matches!(mode, TestMode::Cloud { .. }),
        "density benchmarks require cloud mode"
    );
    let environment = matches!(action, DensityAction::Cell)
        .then(MeasurementEnvironment::remote_from_env)
        .transpose()?;

    let deps = BenchmarkTestDependencies::new(mode, verbosity, 0, false, otlp).await;

    let failure_count = match action {
        DensityAction::Prep => {
            let manifest = run_prep(&deps, section).await.expect("density-prep failed");
            manifest
                .save(prep_manifest_path)
                .expect("failed to write prep manifest");
            info!("Density-prep manifest written to {prep_manifest_path:?}");
            0
        }
        DensityAction::Cell => {
            let environment = environment.expect("cell identity was validated before setup");
            let manifest =
                PrepManifest::load(prep_manifest_path).expect("failed to load prep manifest");

            let probe = ExecutorProbe::new(executor_pod_name, executor_namespace).await;
            let result = match section {
                DensitySection::Agent => {
                    let config = CellConfig {
                        scenario: scenario.expect("--scenario required for --action cell"),
                        mode: agent_mode.expect("--agent-mode required for --action cell"),
                        sharing: sharing.expect("--sharing required for --action cell"),
                        snapshotting,
                        active_fraction,
                        prefill_n: prefill,
                        ramp: ramp.unwrap_or_else(|| {
                            integration_tests::benchmarks::density::DEFAULT_AGENT_RAMP.to_vec()
                        }),
                    };
                    integration_tests::benchmarks::density::agent::run_cell(
                        &config,
                        &manifest,
                        &deps,
                        &probe,
                        environment,
                    )
                    .await
                    .expect("density agent cell failed")
                }
                DensitySection::Schedule => {
                    let config = integration_tests::benchmarks::density::schedule::CellConfig {
                        residency: schedule_target_residency
                            .expect("--schedule-target-residency required for schedule cells"),
                        context_spans: schedule_context_spans
                            .expect("--schedule-context-spans required for schedule cells"),
                        target_pattern: schedule_target_pattern
                            .expect("--schedule-target-pattern required for schedule cells"),
                        rate_period: std::time::Duration::from_secs(
                            schedule_rate_period_secs.unwrap_or_else(|| {
                                integration_tests::benchmarks::density::schedule::DEFAULT_RATE_PERIOD
                                    .as_secs()
                            }),
                        ),
                    };
                    integration_tests::benchmarks::density::schedule::run_cell(
                        &config,
                        ramp.as_deref(),
                        &manifest,
                        &deps,
                        &probe,
                        environment,
                    )
                    .await
                    .expect("density schedule cell failed")
                }
                DensitySection::Promise => {
                    let config = integration_tests::benchmarks::density::promise::CellConfig {
                        payload_size: promise_payload_size
                            .expect("--promise-payload-size required for promise cells"),
                        waiter_presence: promise_waiter_presence
                            .expect("--promise-waiter-presence required for promise cells"),
                        topology: promise_topology
                            .expect("--promise-topology required for promise cells"),
                        runtime: promise_runtime
                            .expect("--promise-runtime required for promise cells"),
                    };
                    integration_tests::benchmarks::density::promise::run_cell(
                        &config,
                        ramp.as_deref(),
                        &manifest,
                        &deps,
                        environment,
                    )
                    .await
                    .expect("density promise cell failed")
                }
            };

            // Emit the cell result as a single-result suite so the JSON shape
            // matches cloud-perf (BenchmarkSuiteResultCollection), and the
            // buildspec can upload it directly to S3.
            let mut suite_result = BenchmarkSuiteResult::new(&format!("density-{section}"));
            suite_result.add(result);
            if let Some(run_id) = cloud_bench_run_id() {
                suite_result.run_id = Some(format!("bench-{run_id}"));
                let metadata = RunMetadata::from_env();
                if !metadata.is_empty() {
                    suite_result.run_metadata = Some(metadata);
                }
            }

            if let Some(path) = &save_to_json {
                suite_result
                    .save_to_json(path)
                    .expect("Failed to save density cell JSON result");
            }

            if json {
                let str = serde_json::to_string(&suite_result)
                    .expect("Failed to serialize density cell result");
                println!("{str}");
            } else {
                println!("{}", suite_result.view());
            }
            suite_result.failure_count() + suite_result.invalid_count() as u64
        }
    };

    deps.kill_all().await;
    Ok(failure_count)
}

// ── Chaos subcommand handling ─────────────────────────────────────────────────

/// Runs one chaos action: the one-time prep, or one scenario end to end.
///
/// The driver never injects the fault itself. `--signal-dir` is where the
/// workflow tells it the fault is active and, later, cleared; see
/// [`integration_tests::chaos::signal`] for the contract.
#[allow(clippy::too_many_arguments)]
async fn run_chaos(
    mode: &TestMode,
    verbosity: Level,
    otlp: bool,
    action: ChaosAction,
    scenario: Option<ChaosScenarioArg>,
    suite: Option<std::path::PathBuf>,
    prep_manifest_path: &std::path::Path,
    signal_dir: Option<std::path::PathBuf>,
    save_to_json: Option<std::path::PathBuf>,
    save_history_to_json: Option<std::path::PathBuf>,
    allow_disabled: bool,
) {
    if !matches!(mode, TestMode::Cloud { .. }) {
        panic!("chaos scenarios require cloud mode");
    }

    let deps = BenchmarkTestDependencies::new(mode, verbosity, 0, false, otlp).await;

    match action {
        ChaosAction::Prep => {
            let manifest = chaos::prep::run_prep(&deps)
                .await
                .expect("chaos-prep failed");
            manifest
                .save(prep_manifest_path)
                .expect("failed to write chaos prep manifest");
            info!("Chaos-prep manifest written to {prep_manifest_path:?}");
        }
        ChaosAction::Scenario => {
            let scenario = scenario.expect("--scenario is required for --action scenario");
            let suite_path = suite.expect("--suite is required for --action scenario");
            let signal_dir = signal_dir.expect("--signal-dir is required for --action scenario");

            let suite = chaos::ChaosSuite::load(&suite_path).expect("failed to load chaos suite");
            let code = match scenario {
                ChaosScenarioArg::S1 => chaos::ScenarioCode::S1,
                ChaosScenarioArg::S8 => chaos::ScenarioCode::S8,
                ChaosScenarioArg::S5 => chaos::ScenarioCode::S5,
                ChaosScenarioArg::S12 => chaos::ScenarioCode::S12,
                ChaosScenarioArg::S13 => chaos::ScenarioCode::S13,
                ChaosScenarioArg::S10 => chaos::ScenarioCode::S10,
                ChaosScenarioArg::S11 => chaos::ScenarioCode::S11,
                ChaosScenarioArg::S3 => chaos::ScenarioCode::S3,
                ChaosScenarioArg::S2 => chaos::ScenarioCode::S2,
                ChaosScenarioArg::S4 => chaos::ScenarioCode::S4,
                ChaosScenarioArg::Mf2 => chaos::ScenarioCode::MF2,
                ChaosScenarioArg::S7 => chaos::ScenarioCode::S7,
                ChaosScenarioArg::S6 => chaos::ScenarioCode::S6,
                ChaosScenarioArg::S9 => chaos::ScenarioCode::S9,
                ChaosScenarioArg::S16 => chaos::ScenarioCode::S16,
                ChaosScenarioArg::S22 => chaos::ScenarioCode::S22,
                ChaosScenarioArg::S14 => chaos::ScenarioCode::S14,
                ChaosScenarioArg::S18 => chaos::ScenarioCode::S18,
                ChaosScenarioArg::S17 => chaos::ScenarioCode::S17,
                ChaosScenarioArg::S15 => chaos::ScenarioCode::S15,
                ChaosScenarioArg::S15A => chaos::ScenarioCode::S15A,
                ChaosScenarioArg::S15B => chaos::ScenarioCode::S15B,
                ChaosScenarioArg::S15C => chaos::ScenarioCode::S15C,
                ChaosScenarioArg::S23 => chaos::ScenarioCode::S23,
                ChaosScenarioArg::Mf1 => chaos::ScenarioCode::MF1,
                ChaosScenarioArg::S21 => chaos::ScenarioCode::S21,
                ChaosScenarioArg::S19 => chaos::ScenarioCode::S19,
            };
            let config = suite
                .scenario(code, allow_disabled)
                .expect("scenario is missing or disabled in the suite")
                .clone();

            let manifest = chaos::prep::ChaosPrepManifest::load(prep_manifest_path)
                .expect("failed to load chaos prep manifest");
            let signals =
                chaos::signal::FaultSignals::new(&signal_dir).expect("failed to open signal dir");
            let outputs = chaos::scenarios::OutputPaths {
                result: save_to_json,
                history: save_history_to_json,
            };

            let result = match code {
                chaos::ScenarioCode::S1 => {
                    chaos::scenarios::s1::run(&config, &manifest, &deps, &signals, &outputs).await
                }
                chaos::ScenarioCode::S8 => {
                    chaos::scenarios::s8::run(&config, &manifest, &deps, &signals, &outputs).await
                }
                chaos::ScenarioCode::S5 => {
                    chaos::scenarios::s5::run(&config, &manifest, &deps, &signals, &outputs).await
                }
                chaos::ScenarioCode::S12 => {
                    chaos::scenarios::s12::run(&config, &manifest, &deps, &signals, &outputs).await
                }
                chaos::ScenarioCode::S13 => {
                    chaos::scenarios::s13::run(&config, &manifest, &deps, &signals, &outputs).await
                }
                chaos::ScenarioCode::S10 => {
                    chaos::scenarios::s10::run(&config, &manifest, &deps, &signals, &outputs).await
                }
                chaos::ScenarioCode::S11 => {
                    chaos::scenarios::s11::run(&config, &manifest, &deps, &signals, &outputs).await
                }
                chaos::ScenarioCode::S3 => {
                    chaos::scenarios::s3::run(&config, &manifest, &deps, &signals, &outputs).await
                }
                chaos::ScenarioCode::S19 => {
                    chaos::scenarios::s19::run(&config, &manifest, &deps, &signals, &outputs).await
                }
                code @ (chaos::ScenarioCode::S4 | chaos::ScenarioCode::MF2) => {
                    chaos::scenarios::dns_fault::run(
                        code, &config, &manifest, &deps, &signals, &outputs,
                    )
                    .await
                }
                code @ (chaos::ScenarioCode::S2 | chaos::ScenarioCode::S21) => {
                    chaos::scenarios::relay_fault::run(
                        code, &config, &manifest, &deps, &signals, &outputs,
                    )
                    .await
                }
                chaos::ScenarioCode::S7 => {
                    chaos::scenarios::s7::run(&config, &manifest, &deps, &signals, &outputs).await
                }
                chaos::ScenarioCode::S6 => {
                    chaos::scenarios::s6::run(&config, &manifest, &deps, &signals, &outputs).await
                }
                chaos::ScenarioCode::S9 => {
                    chaos::scenarios::s9::run(&config, &manifest, &deps, &signals, &outputs).await
                }
                code @ (chaos::ScenarioCode::S14
                | chaos::ScenarioCode::S15
                | chaos::ScenarioCode::S15A
                | chaos::ScenarioCode::S15B
                | chaos::ScenarioCode::S15C
                | chaos::ScenarioCode::S16
                | chaos::ScenarioCode::S17
                | chaos::ScenarioCode::S18
                | chaos::ScenarioCode::S22
                | chaos::ScenarioCode::S23
                | chaos::ScenarioCode::MF1) => {
                    chaos::scenarios::storage_fault::run(
                        code, &config, &manifest, &deps, &signals, &outputs,
                    )
                    .await
                }
            };

            deps.kill_all().await;

            let result = result.expect("chaos scenario failed to produce a result");
            println!("{}", serde_json::to_string_pretty(&result).unwrap());

            // The exit code is what the workflow branches on. Only the narrow
            // set of unambiguous failures in `TerminationReason` gets here — a
            // read-back finding is reported for an operator to judge, not
            // turned into a red run.
            if !result.completed {
                eprintln!(
                    "Chaos scenario {} did not complete: {:?}",
                    result.scenario_code, result.termination_reason
                );
                std::process::exit(1);
            }
            return;
        }
    }

    deps.kill_all().await;
}
