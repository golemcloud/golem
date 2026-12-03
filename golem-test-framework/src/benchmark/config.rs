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

use super::languages::{BENCHMARK_LANGUAGES, RUST, TYPESCRIPT};
use crate::config::benchmark::TestMode;
use clap::{Subcommand, ValueEnum};
use itertools::Itertools;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Subcommand)]
pub enum BenchmarkConfig {
    Benchmark {
        /// Name of the benchmark to be executed
        name: String,

        /// Manual workload version, bumped when the benchmark definition changes.
        #[arg(long, default_value_t = 1)]
        version: u32,

        /// Number of repetitions of the benchmark with the same configuration.
        #[arg(long, default_value = "3")]
        iterations: usize,

        /// Cluster size. Can be repeated for multiple benchmarks runs.
        ///
        /// Not applicable to provided cluster.
        /// The total number of runs is multiplication for the number of different cluster sizes, sizes and lengths.
        #[arg(long, default_values_t = [3])]
        cluster_size: Vec<usize>,

        /// Benchmark-specific size parameter. Can be repeated for multiple benchmarks runs.
        ///
        /// The total number of runs is multiplication for the number of different cluster sizes, sizes and lengths.
        #[arg(long, default_values_t = [10])]
        size: Vec<usize>,

        /// Benchmark-specific length parameter.
        ///
        /// The total number of runs is multiplication for the number of different cluster sizes, sizes and lengths.
        #[arg(long, default_values_t = [100])]
        length: Vec<usize>,

        #[arg(long, default_value = "false")]
        disable_compilation_cache: bool,

        #[command(subcommand)]
        mode: TestMode,
    },
    Suite {
        /// Path to the benchmark suite specification
        path: PathBuf,

        /// Freeze SDK rotation to this UTC date (all partitions and merge must agree).
        #[arg(long)]
        sdk_date: Option<jiff::civil::Date>,

        /// Select every SDK instead of the nightly rotation.
        #[arg(long, requires = "sdk_date")]
        full_matrix: bool,

        /// Check that every component artifact required by the suite exists, then exit
        #[arg(long, default_value = "false")]
        check_artifacts: bool,

        /// Measure only this partition of the suite.
        #[arg(long, value_enum, conflicts_with = "merge_partials", requires_all = ["run_id", "timestamp", "source_commit_sha"])]
        partition: Option<BenchmarkPartition>,

        /// Merge a partial result instead of measuring. Repeat for every partition.
        #[arg(long = "merge-partial", requires = "save_to_json", conflicts_with_all = ["add_to_json", "check_artifacts"])]
        merge_partials: Vec<PathBuf>,

        /// Common logical run ID for all parallel measurements.
        #[arg(long)]
        run_id: Option<String>,

        /// Common RFC3339 logical start time for all parallel measurements.
        #[arg(long)]
        timestamp: Option<jiff::Timestamp>,

        /// Save the results to a new JSON file
        #[arg(long)]
        save_to_json: Option<PathBuf>,

        /// Save the results by appending a new run to an existing JSON file
        #[arg(long)]
        add_to_json: Option<PathBuf>,

        /// Stable identifier for the runner hardware class
        #[arg(long, value_parser = clap::builder::NonEmptyStringValueParser::new())]
        runner_id: Option<String>,

        /// Human-readable runner name
        #[arg(long, requires = "runner_id")]
        runner_label: Option<String>,

        /// Source repository in owner/name form
        #[arg(long)]
        source_repository: Option<String>,

        /// Source commit SHA
        #[arg(long)]
        source_commit_sha: Option<String>,

        /// Source ref, such as refs/heads/main
        #[arg(long)]
        source_ref: Option<String>,

        #[command(subcommand)]
        mode: TestMode,
    },
    /// Cloud density benchmarks. The buildspec drives
    /// the cell-by-cell loop; this subcommand runs exactly one action per
    /// invocation. `--action prep` performs the one-time density-prep and
    /// writes the prep manifest; `--action cell` runs one density cell using a
    /// previously-written manifest.
    Density {
        /// Action to perform: `prep` (one-time setup) or `cell` (run one cell).
        #[arg(long, value_enum)]
        action: DensityAction,

        /// Density section.
        #[arg(long, value_enum, default_value = "agent")]
        section: DensitySectionArg,

        /// Path to the prep manifest. Written by `--action prep`, read by
        /// `--action cell`.
        #[arg(long)]
        prep_manifest: PathBuf,

        /// Cell scenario (required for `--action cell`).
        #[arg(long, value_enum)]
        scenario: Option<DensityScenarioArg>,

        /// Agent durability mode (required for `--action cell`).
        #[arg(long, value_enum)]
        agent_mode: Option<DensityAgentModeArg>,

        /// Component sharing mode (required for `--action cell`).
        #[arg(long, value_enum)]
        sharing: Option<DensitySharingArg>,

        /// Snapshotting mode for cells that support it.
        #[arg(long, value_enum, default_value = "disabled")]
        snapshotting: DensitySnapshottingArg,

        /// Active fraction percentage (scenario create-with-active only).
        #[arg(long)]
        active_fraction: Option<u32>,

        /// Pre-fill agent count (scenario resume-under-saturation only).
        #[arg(long)]
        prefill: Option<u32>,

        /// Comma-separated increasing agent-count ramp the cell walks (e.g.
        /// `100,250,500,1000`). Supplied per-cell by the buildspec from the
        /// suite YAML. When omitted, the built-in default ramp is used.
        #[arg(long, value_delimiter = ',')]
        ramp: Option<Vec<u32>>,

        /// Schedule-density target residency.
        #[arg(long, value_enum)]
        schedule_target_residency: Option<DensityScheduleTargetResidencyArg>,

        /// Number of invocation-context spans added before scheduling an action.
        #[arg(long)]
        schedule_context_spans: Option<u32>,

        /// Schedule-density target distribution.
        #[arg(long, value_enum)]
        schedule_target_pattern: Option<DensityScheduleTargetPatternArg>,

        /// Duration of each schedule-density rate step in seconds.
        #[arg(long)]
        schedule_rate_period_secs: Option<u64>,

        /// Bytes passed to `complete_promise` for a promise-density cell.
        #[arg(long)]
        promise_payload_size: Option<usize>,

        /// Whether a promise-density completion finds an active waiter.
        #[arg(long, value_enum)]
        promise_waiter_presence: Option<DensityPromiseWaiterPresenceArg>,

        /// Worker-executor topology selected by the workflow for this cell.
        #[arg(long, value_enum)]
        promise_topology: Option<DensityPromiseTopologyArg>,

        /// Guest runtime used by a promise-density cell.
        #[arg(long, value_enum)]
        promise_runtime: Option<DensityPromiseRuntimeArg>,

        /// Optional executor pod name for `kubectl` restart-count polling
        /// (drives the catastrophic pod-restart condition).
        #[arg(long)]
        executor_pod_name: Option<String>,

        /// Kubernetes namespace of the executor pod.
        #[arg(long, default_value = "golem-release")]
        executor_namespace: String,

        /// Save the cell result to a JSON file.
        #[arg(long)]
        save_to_json: Option<PathBuf>,

        #[command(subcommand)]
        mode: TestMode,
    },
    /// Cloud chaos scenarios. One scenario per invocation, driven by the
    /// workflow.
    ///
    /// The driver deliberately knows nothing about Kubernetes or Chaos Mesh: the
    /// workflow injects the fault and tells the driver about it by dropping JSON
    /// files into `--signal-dir` (see `integration_tests::chaos::signal`).
    Chaos {
        /// Action to perform: `prep` (one-time setup) or `scenario` (run one
        /// scenario end to end).
        #[arg(long, value_enum)]
        action: ChaosAction,

        /// Scenario code to run (required for `--action scenario`).
        #[arg(long, value_enum)]
        scenario: Option<ChaosScenarioArg>,

        /// Run a scenario the suite YAML marks `enabled: false`.
        ///
        /// `enabled` means "part of the default suite", and the workflow is what
        /// enforces it. This flag exists so a prototype scenario can be off for
        /// every ordinary run and still runnable on demand, without the two
        /// gates disagreeing — the workflow passes it exactly when an operator
        /// named a disabled scenario explicitly.
        #[arg(long, default_value_t = false)]
        allow_disabled: bool,

        /// Path to the chaos suite YAML holding the scenario's configuration.
        /// Required for `--action scenario`; the entry whose `code` matches
        /// `--scenario` supplies the fault, phase and workload settings.
        #[arg(long)]
        suite: Option<PathBuf>,

        /// Path to the prep manifest. Written by `--action prep`, read by
        /// `--action scenario`.
        #[arg(long)]
        prep_manifest: PathBuf,

        /// Directory the driver and the workflow exchange fault signals through.
        /// Required for `--action scenario`.
        #[arg(long)]
        signal_dir: Option<PathBuf>,

        /// Save the scenario result to a JSON file. Also written on abort, with
        /// whatever the run got through.
        #[arg(long)]
        save_to_json: Option<PathBuf>,

        /// Save the operation history to a JSON file.
        #[arg(long)]
        save_history_to_json: Option<PathBuf>,

        #[command(subcommand)]
        mode: TestMode,
    },
}

/// Density subcommand action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum DensityAction {
    Prep,
    Cell,
}

/// Density section selector for the CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum DensitySectionArg {
    Agent,
    Schedule,
    Promise,
}

/// Agent-density scenario selector for the CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum DensityScenarioArg {
    CreateOnly,
    CreateWithActive,
    ConcurrentActive,
    ResumeUnderSaturation,
}

/// Agent durability mode selector for the CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum DensityAgentModeArg {
    Durable,
    Ephemeral,
}

/// Component sharing mode selector for the CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum DensitySharingArg {
    Shared,
    PerAgent,
}

/// Snapshotting mode selector for density cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum DensitySnapshottingArg {
    Disabled,
    Enabled,
}

/// Target residency mode for schedule-density cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum DensityScheduleTargetResidencyArg {
    Warm,
    Cold,
}

/// Target distribution for schedule-density cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum DensityScheduleTargetPatternArg {
    Spread,
    Realistic,
}

/// Waiter state at promise completion time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum DensityPromiseWaiterPresenceArg {
    Cold,
    Warm,
    Mixed,
}

/// Worker-executor topology used by a promise-density cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum DensityPromiseTopologyArg {
    OnePod,
    TwoPod,
}

/// Guest runtime used by a promise-density cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum DensityPromiseRuntimeArg {
    Rust,
    Ts,
}

/// Chaos subcommand action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ChaosAction {
    Prep,
    Scenario,
}

/// Chaos scenario selector for the CLI. Codes match the scenario catalog in the
/// Cloud Chaos Tests v1 project and the `code` fields in the suite YAML.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ChaosScenarioArg {
    /// Shard-manager to executor network partition.
    S1,
    /// Executor pod kill with pinned HTTP invocations in flight.
    S8,
    /// Executor pod kill during an automatic component update.
    S5,
    /// Shard-manager pod restart under mixed workload.
    S12,
    /// Rolling executor restarts under load.
    S13,
    /// Executor pod kill while scheduled actions are between claim and fire.
    S10,
    /// Executor pod kill while agents are suspended on promises being completed.
    S11,
    /// Executor cut off from worker-service while it keeps its shards.
    S3,
    /// Two executors cut off from each other while agents on one invoke agents
    /// on the other. The control: the link carries no traffic.
    S2,
    /// One executor unable to resolve the shard manager's name, while its
    /// connection to it stays up. The second control: that connection is built
    /// once with an infinite idle TTL, so DNS is never consulted again.
    S4,
    /// The same DNS failure, held across a shard-manager restart so the
    /// executor has to rebuild the connection and resolve a name that no longer
    /// resolves. S4's companion.
    Mf2,
    /// Executor pod kill while agents are having their state reverted.
    S7,
    /// Executor pod kill while agents are being deleted.
    S6,
    /// Executor pod kill while a component rollback is in flight.
    S9,
    /// Executors cut off from the key-value PostgreSQL cluster for about as
    /// long as an AWS storage failover takes.
    S16,
    /// The same cut, held for longer than the key-value retry budget.
    S22,
    /// Executors cut off from the indexed-oplog PostgreSQL cluster for the
    /// length of a writer failover.
    S14,
    /// Executors cut off from the Redis cache in front of the key-value layer,
    /// for longer than a caller is willing to wait.
    S18,
    /// The same Redis cache slowed rather than removed.
    S17,
    /// The key-value PostgreSQL cluster slowed rather than removed. S17's
    /// mirror on the other half of the split key-value layer.
    S15,
    /// S15 driving `ephemeral` alone: the control for the elimination series.
    S15A,
    /// S15A plus `durable`.
    S15B,
    /// S15B plus `promise`.
    S15C,
    /// The indexed-oplog PostgreSQL cluster slowed rather than removed. S14's
    /// mirror, and the one delay with no control stream: every agent commits
    /// its oplog to that cluster.
    S23,
    /// The first composed fault: a worker-executor killed while the key-value
    /// PostgreSQL cluster is unreachable.
    Mf1,
    /// Worker-service CPU saturation while agents drive cross-pod RPC. S2's
    /// populations with the fault moved off the link and onto the relay.
    S21,
    /// One executor's wall clock moved half a minute behind the cluster, where
    /// the quota lease is the only contract two clocks are compared across.
    S19,
}

impl BenchmarkConfig {
    pub fn mode(&self) -> &TestMode {
        match self {
            BenchmarkConfig::Benchmark { mode, .. }
            | BenchmarkConfig::Suite { mode, .. }
            | BenchmarkConfig::Density { mode, .. }
            | BenchmarkConfig::Chaos { mode, .. } => mode,
        }
    }

    pub fn iterations(&self) -> usize {
        match self {
            BenchmarkConfig::Benchmark { iterations, .. } => *iterations,
            BenchmarkConfig::Suite { .. }
            | BenchmarkConfig::Density { .. }
            | BenchmarkConfig::Chaos { .. } => 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Hash, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RunConfig {
    pub cluster_size: usize,
    pub size: usize,
    pub length: usize,
    pub disable_compilation_cache: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchmarkSuite {
    pub name: String,
    pub benchmarks: Vec<BenchmarkSuiteItem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum BenchmarkPartition {
    Startup,
    DurabilityEcho,
    Bulk,
    Streaming,
}

impl BenchmarkSuite {
    pub fn select_sdks(&self, selection: &super::languages::SdkSelection) -> Self {
        Self {
            name: self.name.clone(),
            benchmarks: self
                .benchmarks
                .iter()
                .filter(|item| selection.includes_entry(&item.name))
                .cloned()
                .collect(),
        }
    }

    pub fn validate_entry_names(&self) -> anyhow::Result<()> {
        let mut names = std::collections::BTreeSet::new();
        for item in &self.benchmarks {
            let name = if item.disable_compilation_cache.unwrap_or_default() {
                format!("{}-no-cache", item.name)
            } else {
                item.name.clone()
            };
            anyhow::ensure!(names.insert(name.clone()), "duplicate suite entry {name}");
        }
        Ok(())
    }

    pub fn fixture_names(&self) -> std::collections::BTreeSet<&'static str> {
        let mut fixtures = std::collections::BTreeSet::new();
        for benchmark in &self.benchmarks {
            if benchmark.name == "postgres-uuidv8" {
                continue;
            }
            if benchmark.name == "throughput-large-input-effect" {
                fixtures.insert(super::languages::EFFECT.fixture);
                continue;
            }
            if let Some(sdk) = super::languages::Sdk::for_entry(&benchmark.name) {
                if benchmark.name.starts_with("recovery-")
                    || benchmark.name.starts_with("warm-start-")
                    || benchmark.name.starts_with("deploy-api-cached-")
                {
                    fixtures.insert(sdk.recovery_fixture().0);
                    continue;
                }
                fixtures.insert(sdk.language().fixture);
                if benchmark.name.starts_with("streaming-tool-") {
                    fixtures.insert("golem_it_tool_streaming_rust_provider_release");
                }
                continue;
            }
            let names: &[&str] = match benchmark.name.as_str() {
                "cold-start-unknown-medium" | "latency-medium" => &[TYPESCRIPT.fixture],
                "throughput-echo"
                | "throughput-echo-aggregate"
                | "throughput-large-input"
                | "throughput-large-input-aggregate"
                | "throughput-cpu-intensive"
                | "throughput-cpu-intensive-aggregate" => {
                    fixtures.extend(BENCHMARK_LANGUAGES.iter().map(|language| language.fixture));
                    continue;
                }
                "streaming-tool" => &[
                    "golem_it_tool_streaming_rust_caller_release",
                    "golem_it_tool_streaming_rust_provider_release",
                ],
                name if name == "streaming-rpc" || name.starts_with("streaming-rpc-") => {
                    &["golem_it_agent_rpc_rust_release"]
                }
                _ => &[RUST.fixture],
            };
            fixtures.extend(names);
        }
        fixtures
    }

    pub fn fingerprint(&self) -> String {
        use sha2::{Digest, Sha256};
        format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(self).expect("suite is serializable"))
        )
    }

    pub fn select_partition(&self, partition: BenchmarkPartition) -> anyhow::Result<Self> {
        anyhow::ensure!(
            self.benchmarks.iter().all(|item| item.partition.is_some()),
            "every entry in a partitioned suite must name a partition"
        );
        let benchmarks: Vec<_> = self
            .benchmarks
            .iter()
            .filter(|item| item.partition == Some(partition))
            .cloned()
            .collect();
        anyhow::ensure!(!benchmarks.is_empty(), "requested partition has no entries");
        Ok(Self {
            name: self.name.clone(),
            benchmarks,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(try_from = "BenchmarkSuiteItemInput")]
pub struct BenchmarkSuiteItem {
    pub name: String,
    pub version: u32,
    pub iterations: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partition: Option<BenchmarkPartition>,
    pub cluster_size: Vec<usize>,
    pub size: Vec<usize>,
    pub length: Vec<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disable_compilation_cache: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BenchmarkSuiteItemInput {
    name: String,
    version: Option<u32>,
    iterations: usize,
    partition: Option<BenchmarkPartition>,
    cluster_size: Vec<usize>,
    size: Vec<usize>,
    length: Vec<usize>,
    disable_compilation_cache: Option<bool>,
}

impl TryFrom<BenchmarkSuiteItemInput> for BenchmarkSuiteItem {
    type Error = String;

    fn try_from(input: BenchmarkSuiteItemInput) -> Result<Self, Self::Error> {
        let version = input
            .version
            .ok_or_else(|| format!("benchmark {} requires a manual version", input.name))?;
        if input.iterations == 0 {
            return Err(format!(
                "benchmark {} requires at least one iteration",
                input.name
            ));
        }
        Ok(Self {
            name: input.name,
            version,
            iterations: input.iterations,
            partition: input.partition,
            cluster_size: input.cluster_size,
            size: input.size,
            length: input.length,
            disable_compilation_cache: input.disable_compilation_cache,
        })
    }
}

impl BenchmarkSuiteItem {
    pub fn runs(&self, mode: &TestMode) -> Vec<RunConfig> {
        let cluster_size: Vec<usize> = match mode {
            TestMode::Provided { .. } | TestMode::Cloud { .. } => {
                vec![0]
            }
            _ => self
                .cluster_size
                .iter()
                .copied()
                .unique()
                .sorted()
                .collect(),
        };

        let size = self
            .size
            .iter()
            .copied()
            .unique()
            .sorted()
            .collect::<Vec<_>>();
        let length = self
            .length
            .iter()
            .copied()
            .unique()
            .sorted()
            .collect::<Vec<_>>();

        let mut res = Vec::new();

        for cluster_size in cluster_size {
            for &size in &size {
                for &length in &length {
                    res.push(RunConfig {
                        cluster_size,
                        size,
                        length,
                        disable_compilation_cache: self
                            .disable_compilation_cache
                            .unwrap_or_default(),
                    })
                }
            }
        }

        res
    }
}

/// Smoke tests for cloud-mode wiring that do not require running services.
///
/// For a full end-to-end smoke test that exercises actual HTTP clients,
/// cleanup, and the benchmark API contract, run the binary directly against a
/// local Spawned cluster:
///
/// ```text
/// cargo run --bin benchmarks -- benchmark cold-start-unknown-small \
///   --size 1 --iterations 1 --length 0 \
///   cloud \
///   --api-url http://localhost:8081 \
///   --apps-base-domain golem.cloud \
///   --admin-account-id <uuid> \
///   --admin-account-email <email> \
///   --admin-account-token <token> \
///   --builtin-plugin-owner-account-id <uuid> \
///   --default-plan-id <uuid>
/// ```
#[cfg(test)]
mod cloud_mode_smoke {
    use super::*;
    use test_r::test;
    use url::Url;
    use uuid::Uuid;

    #[test]
    fn sdk_selection_filters_before_fixture_and_partition_expansion() {
        use crate::benchmark::languages::{Sdk, SdkSelection};
        let suite: BenchmarkSuite = serde_yaml::from_str(include_str!(
            "../../../integration-tests/benchmark_suites/ci.yaml"
        ))
        .unwrap();
        for offset in 0..4 {
            let date = jiff::civil::date(1970, 1, 1)
                .checked_add(jiff::Span::new().days(offset))
                .unwrap();
            let selection = SdkSelection::new(date, false);
            let selected = suite.select_sdks(&selection);
            let fixtures = selected.fixture_names();
            assert!(fixtures.contains("benchmark_agent_ts"));
            assert_eq!(
                fixtures.contains("benchmark_agent_effect"),
                selection.selected.contains(&Sdk::Effect),
            );
            assert_eq!(
                selected
                    .benchmarks
                    .iter()
                    .any(|entry| entry.name == "throughput-large-input-effect"),
                selection.selected.contains(&Sdk::Effect),
            );
            for sdk in Sdk::ALL {
                assert_eq!(
                    fixtures.contains(sdk.language().fixture),
                    selection.selected.contains(&sdk),
                    "fixture selection for {sdk:?} on {date}"
                );
            }
            for partition in BenchmarkPartition::value_variants() {
                let partition = selected.select_partition(*partition).unwrap();
                assert!(partition.benchmarks.iter().all(|item| {
                    Sdk::for_entry(&item.name).is_none_or(|sdk| selection.selected.contains(&sdk))
                }));
            }
            assert!(
                selected
                    .benchmarks
                    .iter()
                    .any(|item| item.name == "throughput-echo")
            );
            assert!(
                selected
                    .benchmarks
                    .iter()
                    .any(|item| item.name == "streaming-rpc-ts")
            );
        }
        assert_eq!(
            suite
                .select_sdks(&SdkSelection::new(jiff::civil::date(2026, 1, 1), true))
                .benchmarks
                .len(),
            suite.benchmarks.len()
        );
        for (entry, fixture) in [
            ("cold-start-unknown-medium", "benchmark_agent_ts"),
            ("latency-medium", "benchmark_agent_ts"),
            ("throughput-large-input-effect", "benchmark_agent_effect"),
            ("streaming-rpc-ts", "benchmark_agent_ts_workloads"),
            (
                "cold-start-unknown-effect",
                "benchmark_agent_effect_workloads",
            ),
        ] {
            let isolated = BenchmarkSuite {
                name: suite.name.clone(),
                benchmarks: suite
                    .benchmarks
                    .iter()
                    .filter(|item| item.name == entry)
                    .cloned()
                    .collect(),
            };
            assert!(!isolated.benchmarks.is_empty(), "missing entry {entry}");
            assert_eq!(
                isolated.fixture_names(),
                [fixture].into(),
                "fixtures for {entry}"
            );
        }
    }

    #[test]
    fn ci_partitions_cover_every_expanded_entry_exactly_once() {
        use crate::config::BenchmarkCliParameters;
        use clap::Parser;
        use std::collections::BTreeSet;
        let params =
            BenchmarkCliParameters::parse_from(["benchmarks", "benchmark", "noop", "spawned"]);
        let suite: BenchmarkSuite = serde_yaml::from_str(include_str!(
            "../../../integration-tests/benchmark_suites/ci.yaml"
        ))
        .unwrap();
        let workflow: serde_yaml::Value =
            serde_yaml::from_str(include_str!("../../../.github/workflows/benchmark.yaml"))
                .unwrap();
        let jobs: Vec<BenchmarkPartition> = serde_yaml::from_value(
            workflow["jobs"]["run-benchmark"]["strategy"]["matrix"]["partition"].clone(),
        )
        .unwrap();
        assert_eq!(
            jobs.iter().copied().collect::<BTreeSet<_>>(),
            BenchmarkPartition::value_variants()
                .iter()
                .copied()
                .collect()
        );
        let expanded = |suite: &BenchmarkSuite| {
            suite
                .benchmarks
                .iter()
                .flat_map(|item| {
                    assert!(item.iterations >= 3);
                    item.runs(params.benchmark_config.mode())
                        .into_iter()
                        .map(|config| serde_json::to_string(&(&item.name, config)).unwrap())
                })
                .collect::<Vec<_>>()
        };
        let expected = expanded(&suite);
        let selected: Vec<_> = jobs
            .into_iter()
            .flat_map(|partition| expanded(&suite.select_partition(partition).unwrap()))
            .collect();
        let selected_set: BTreeSet<_> = selected.iter().cloned().collect();
        assert_eq!(
            selected.len(),
            selected_set.len(),
            "an expanded entry belongs to multiple jobs"
        );
        assert_eq!(selected_set, expected.into_iter().collect());
        let mut invalid = suite.clone();
        invalid.benchmarks[0].partition = None;
        assert!(
            invalid
                .select_partition(BenchmarkPartition::Startup)
                .is_err()
        );
    }

    #[test]
    fn suites_require_named_manual_versions_and_positive_iterations() {
        let yaml = "name: example\nbenchmarks:\n  - name: asymmetric-case\n    iterations: 3\n    clusterSize: [1]\n    size: [7]\n    length: [13]\n";
        let error = serde_yaml::from_str::<BenchmarkSuite>(yaml)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("asymmetric-case") && error.contains("version"),
            "{error}"
        );
        let versioned = yaml.replace("    iterations:", "    version: 2\n    iterations:");
        assert_eq!(
            serde_yaml::from_str::<BenchmarkSuite>(&versioned)
                .unwrap()
                .benchmarks[0]
                .version,
            2
        );
        assert!(
            serde_yaml::from_str::<BenchmarkSuite>(
                &versioned.replace("iterations: 3", "iterations: 0")
            )
            .is_err()
        );
        for yaml in [
            include_str!("../../../integration-tests/benchmark_suites/ci.yaml"),
            include_str!("../../../integration-tests/benchmark_suites/cloud-perf.yaml"),
            include_str!("../../../integration-tests/benchmark_suites/mcp-latency.yaml"),
            include_str!("../../../integration-tests/benchmark_suites/streaming.yaml"),
            include_str!("../../../integration-tests/benchmark_suites/quick-all.yaml"),
            include_str!("../../../integration-tests/benchmark_suites/gol-552-smoke.yaml"),
        ] {
            serde_yaml::from_str::<BenchmarkSuite>(yaml).unwrap();
        }
    }

    fn cloud_mode() -> TestMode {
        TestMode::Cloud {
            api_url: Url::parse("https://release.dev-api.golem.cloud").unwrap(),
            apps_base_domain: "apps.dev.golem.cloud".to_string(),
            admin_account_token: "test-token".to_string(),
            builtin_plugin_owner_account_id: Uuid::nil(),
            default_plan_id: Uuid::nil(),
            shard_manager_grpc_host: None,
            shard_manager_grpc_port: None,
            component_directory: "test-components".to_string(),
        }
    }

    /// Cloud mode always returns exactly one `RunConfig` with `cluster_size=0`,
    /// regardless of how many `cluster_size` values the suite item specifies.
    #[test]
    fn runs_returns_single_cluster_size_zero_run() {
        let mode = cloud_mode();
        let item = BenchmarkSuiteItem {
            name: "cold-start-unknown-small".to_string(),
            version: 1,
            iterations: 3,
            partition: None,
            cluster_size: vec![1, 3, 5], // must be ignored in cloud mode
            size: vec![10],
            length: vec![100],
            disable_compilation_cache: None,
        };
        let runs = item.runs(&mode);
        assert_eq!(runs.len(), 1, "cloud mode ignores cluster_size variations");
        assert_eq!(runs[0].cluster_size, 0, "cloud mode cluster_size must be 0");
        assert_eq!(runs[0].size, 10);
        assert_eq!(runs[0].length, 100);
    }

    /// Multiple size and length combinations still expand normally; only
    /// `cluster_size` is collapsed.
    #[test]
    fn runs_expands_size_and_length_but_not_cluster_size() {
        let mode = cloud_mode();
        let item = BenchmarkSuiteItem {
            name: "latency-small".to_string(),
            version: 1,
            iterations: 1,
            partition: None,
            cluster_size: vec![1, 3],
            size: vec![5, 10],
            length: vec![50, 100],
            disable_compilation_cache: None,
        };
        let runs = item.runs(&mode);
        // 1 (collapsed cluster_size) × 2 sizes × 2 lengths = 4 runs
        assert_eq!(runs.len(), 4);
        for r in &runs {
            assert_eq!(r.cluster_size, 0);
        }
    }
}

#[cfg(test)]
mod metadata_cli {
    use super::*;
    use clap::Parser;
    use test_r::test;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        config: BenchmarkConfig,
    }

    #[test]
    fn suite_accepts_runner_and_source_metadata() {
        let cli = Cli::try_parse_from([
            "test",
            "suite",
            "--check-artifacts",
            "--runner-id",
            "amp-orb-a1.xxlarge",
            "--runner-label",
            "Amp orb (a1.xxlarge)",
            "--source-repository",
            "golemcloud/golem",
            "--source-commit-sha",
            "0123456789abcdef",
            "--source-ref",
            "refs/heads/main",
            "suite.yaml",
            "spawned",
        ])
        .unwrap();

        let BenchmarkConfig::Suite {
            check_artifacts,
            runner_id,
            runner_label,
            source_repository,
            source_commit_sha,
            source_ref,
            ..
        } = cli.config
        else {
            panic!("expected suite configuration");
        };
        assert!(check_artifacts);
        assert_eq!(runner_id.as_deref(), Some("amp-orb-a1.xxlarge"));
        assert_eq!(runner_label.as_deref(), Some("Amp orb (a1.xxlarge)"));
        assert_eq!(source_repository.as_deref(), Some("golemcloud/golem"));
        assert_eq!(source_commit_sha.as_deref(), Some("0123456789abcdef"));
        assert_eq!(source_ref.as_deref(), Some("refs/heads/main"));
    }

    #[test]
    fn runner_label_requires_runner_id() {
        let result = Cli::try_parse_from([
            "test",
            "suite",
            "--runner-label",
            "Amp orb",
            "suite.yaml",
            "spawned",
        ]);

        assert!(result.is_err());
    }
}
