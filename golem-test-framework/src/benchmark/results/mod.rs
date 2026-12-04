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

use crate::benchmark::config::RunConfig;
use crate::benchmark::{BenchmarkPartition, BenchmarkRecorder, BenchmarkSuite, InvalidReason};
use colored::Colorize;
use comfy_table::presets::NOTHING;
use comfy_table::{Attribute, Cell, CellAlignment, ContentArrangement, Table};
use itertools::Itertools;
use serde::de::{Error, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_with::{DurationMilliSecondsWithFrac, serde_as};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::fmt::Write;
use std::fmt::{Debug, Display, Formatter};
use std::path::Path;
use std::time::Duration;
use sysinfo::System;

#[derive(Clone, Eq, PartialEq, Hash)]
pub struct ResultKey {
    name: String,
    primary: bool,
}

impl ResultKey {
    pub fn is_primary(&self) -> bool {
        self.primary
    }

    pub fn primary(name: impl AsRef<str>) -> Self {
        Self {
            name: name.as_ref().to_string(),
            primary: true,
        }
    }

    pub fn secondary(name: impl AsRef<str>) -> Self {
        Self {
            name: name.as_ref().to_string(),
            primary: false,
        }
    }
}

impl Debug for ResultKey {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.name)
    }
}

impl Display for ResultKey {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.name)
    }
}

impl PartialOrd<Self> for ResultKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ResultKey {
    fn cmp(&self, other: &Self) -> Ordering {
        self.name.cmp(&other.name)
    }
}

impl From<String> for ResultKey {
    fn from(name: String) -> Self {
        Self::primary(name)
    }
}

impl From<&str> for ResultKey {
    fn from(name: &str) -> Self {
        Self::primary(name)
    }
}

impl Serialize for ResultKey {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if self.primary {
            serializer.serialize_str(&self.name)
        } else {
            serializer.serialize_str(&format!("{}__secondary", self.name))
        }
    }
}

impl<'de> Deserialize<'de> for ResultKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ResultKeyVisitor;

        impl Visitor<'_> for ResultKeyVisitor {
            type Value = ResultKey;

            fn expecting(&self, formatter: &mut Formatter) -> fmt::Result {
                formatter.write_str("struct ResultKey")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: Error,
            {
                let name = v.to_string();
                if name.ends_with("__secondary") {
                    Ok(ResultKey {
                        name: name[0..(name.len() - "__secondary".len())].to_string(),
                        primary: false,
                    })
                } else {
                    Ok(ResultKey {
                        name,
                        primary: true,
                    })
                }
            }
        }

        const FIELDS: &[&str] = &["secs", "nanos"];
        deserializer.deserialize_struct("Duration", FIELDS, ResultKeyVisitor)
    }
}

#[serde_as]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DurationResult {
    #[serde_as(as = "DurationMilliSecondsWithFrac")]
    pub avg: Duration,
    #[serde_as(as = "DurationMilliSecondsWithFrac")]
    pub min: Duration,
    #[serde_as(as = "DurationMilliSecondsWithFrac")]
    pub max: Duration,
    #[serde_as(as = "DurationMilliSecondsWithFrac")]
    pub median: Duration,
    #[serde_as(as = "DurationMilliSecondsWithFrac")]
    pub p90: Duration,
    #[serde_as(as = "DurationMilliSecondsWithFrac")]
    pub p95: Duration,
    #[serde_as(as = "DurationMilliSecondsWithFrac")]
    pub p99: Duration,
    #[serde(skip)]
    pub all: Vec<Duration>,
    #[serde(skip)]
    pub per_iteration: Vec<Vec<Duration>>,
    #[serde(skip)]
    locked: bool,
}

impl DurationResult {
    pub fn is_empty(&self) -> bool {
        self.all.is_empty()
    }

    pub fn add_iteration(&mut self, durations: &[Duration]) {
        assert!(!self.locked);

        self.per_iteration.push(durations.to_vec());
        self.all.extend_from_slice(durations);

        self.min = Duration::MAX;
        self.max = Duration::ZERO;
        let count = self.all.len() as u128;
        let mut mean_nanos = 0;
        let mut remainder = 0;

        for duration in &self.all {
            self.min = self.min.min(*duration);
            self.max = self.max.max(*duration);
            // Divide before summing so the intermediate value stays representable.
            mean_nanos += duration.as_nanos() / count;
            remainder += duration.as_nanos() % count;
        }
        mean_nanos += remainder / count;
        self.avg = Duration::new(
            (mean_nanos / 1_000_000_000) as u64,
            (mean_nanos % 1_000_000_000) as u32,
        );

        fn percentile(k: f64, sorted_series: &[Duration]) -> Duration {
            assert!(!sorted_series.is_empty());
            assert!((0.0..=100.0).contains(&k));

            let n = sorted_series.len();
            let p = (k / 100.0) * (n as f64 - 1.0);
            let p0 = p.floor() as usize;
            let p1 = p.ceil() as usize;
            if p0 == p1 {
                sorted_series[p0]
            } else {
                let d = p - (p0 as f64);
                sorted_series[p0] + (sorted_series[p1] - sorted_series[p0]).mul_f64(d)
            }
        }

        let mut sorted = self.all.clone();
        sorted.sort();
        self.median = percentile(50.0, &sorted);
        self.p90 = percentile(90.0, &sorted);
        self.p95 = percentile(95.0, &sorted);
        self.p99 = percentile(99.0, &sorted);
    }

    pub fn drop_details(&mut self) {
        self.all = vec![];
        self.per_iteration = vec![];
        self.locked = true;
    }
}

impl Default for DurationResult {
    fn default() -> Self {
        Self {
            avg: Duration::ZERO,
            min: Duration::MAX,
            max: Duration::ZERO,
            median: Duration::ZERO,
            p90: Duration::ZERO,
            p95: Duration::ZERO,
            p99: Duration::ZERO,
            all: Vec::new(),
            per_iteration: Vec::new(),
            locked: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CountResult {
    pub avg: u64,
    pub min: u64,
    pub max: u64,
    #[serde(skip)]
    pub all: Vec<u64>,
    #[serde(skip)]
    pub per_iteration: Vec<Vec<u64>>,
    #[serde(skip)]
    locked: bool,
}

impl CountResult {
    pub fn add_iteration(&mut self, counts: &[u64]) {
        assert!(!self.locked);

        self.per_iteration.push(counts.to_vec());
        self.all.extend_from_slice(counts);

        self.min = u64::MAX;
        self.max = 0;
        let mut total = 0u128;

        for count in &self.all {
            self.min = self.min.min(*count);
            self.max = self.max.max(*count);
            total += u128::from(*count);
        }
        self.avg = (total / self.all.len() as u128) as u64;
    }

    pub fn drop_details(&mut self) {
        self.all = vec![];
        self.per_iteration = vec![];
        self.locked = true;
    }
}

impl Default for CountResult {
    fn default() -> Self {
        Self {
            avg: 0,
            min: u64::MAX,
            max: 0,
            all: Vec::new(),
            per_iteration: Vec::new(),
            locked: false,
        }
    }
}

/// Limit distinct messages in the console summary. JSON retains all messages.
pub const MAX_FAILURE_SAMPLES: usize = 5;

/// Failed attempts or benchmark phases recorded against one measurement key.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FailureResult {
    pub count: u64,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub samples: Vec<String>,
    /// Every failure, in attempt order within each recorded iteration.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub per_iteration: Vec<Vec<String>>,
}

impl FailureResult {
    pub fn add_iteration(&mut self, messages: &[String]) {
        self.count += messages.len() as u64;
        self.per_iteration.push(messages.to_vec());
        for message in messages {
            if self.samples.len() >= MAX_FAILURE_SAMPLES {
                break;
            }
            if !self.samples.contains(message) {
                self.samples.push(message.clone());
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunConfigView {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    cluster_size: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    length: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    size: Option<usize>,
}

impl PartialOrd<Self> for RunConfigView {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for RunConfigView {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.cluster_size, self.length, self.size).cmp(&(
            other.cluster_size,
            other.length,
            other.size,
        ))
    }
}

impl Display for RunConfigView {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let mut scope = Vec::new();
        if let Some(cluster_size) = self.cluster_size {
            scope.push(format!("cluster size {cluster_size}"));
        }
        if let Some(length) = self.length {
            scope.push(format!("length {length}"));
        }
        if let Some(size) = self.size {
            scope.push(format!("size {size}"));
        }
        if !scope.is_empty() {
            write!(f, " ({})", scope.join(", "))?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DurationResultView {
    pub avg: Duration,
    pub min: Duration,
    pub max: Duration,
    pub median: Duration,
    pub p90: Duration,
    pub p95: Duration,
    pub p99: Duration,
}

impl From<&DurationResult> for DurationResultView {
    fn from(value: &DurationResult) -> Self {
        Self {
            avg: value.avg,
            min: value.min,
            max: value.max,
            median: value.median,
            p90: value.p90,
            p95: value.p95,
            p99: value.p99,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CountResultView {
    pub avg: u64,
    pub min: u64,
    pub max: u64,
}

impl From<&CountResult> for CountResultView {
    fn from(value: &CountResult) -> Self {
        Self {
            avg: value.avg,
            min: value.min,
            max: value.max,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchmarkResultItemView {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    config: Option<RunConfigView>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    duration: Option<DurationResultView>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    count: Option<CountResultView>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FailureView {
    config: RunConfigView,
    key: ResultKey,
    count: u64,
    samples: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InvalidRunView {
    config: RunConfigView,
    reasons: Vec<InvalidReason>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchmarkResultView {
    name: String,
    description: String,
    results: HashMap<ResultKey, Vec<BenchmarkResultItemView>>,
    failures: Vec<FailureView>,
    invalid_runs: Vec<InvalidRunView>,
}

impl BenchmarkResultView {
    pub fn failure_count(&self) -> u64 {
        self.failures.iter().map(|failure| failure.count).sum()
    }
}

impl Display for BenchmarkResultView {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        for run in &self.invalid_runs {
            for reason in &run.reasons {
                writeln!(f, "INVALID{}: {reason}", run.config)?;
            }
        }
        if !self.failures.is_empty() {
            writeln!(
                f,
                "{}",
                format!(
                    "FAILURES: {} failed attempts in '{}'",
                    self.failure_count(),
                    self.name
                )
                .red()
                .bold()
            )?;
            for failure in &self.failures {
                let config = &failure.config;
                writeln!(
                    f,
                    "{}",
                    format!(
                        "  {} failed attempts for '{}'{}",
                        failure.count, failure.key, config
                    )
                    .red()
                )?;
                for sample in &failure.samples {
                    writeln!(f, "    - {sample}")?;
                }
            }
            writeln!(f)?;
        }

        for (key, items) in self.results.iter().sorted_by_key(|(k, _)| (*k).clone()) {
            writeln!(f, "{} '{}':", "Results for".bold(), key)?;

            let first_config = items
                .first()
                .expect("At lease one result expected")
                .config
                .as_ref()
                .expect("Config expected for multiple results");
            let show_cluster_size = first_config.cluster_size.is_some();
            let show_size = first_config.size.is_some();
            let show_length = first_config.length.is_some();
            let show_duration = items.iter().any(|i| i.duration.is_some());
            let show_count = items.iter().any(|i| i.count.is_some());
            // When every count is a single reported value (avg == min == max),
            // the three-column avg/min/max table is noise — collapse it to one
            // "Count" column. Real distributions (where the three differ for any
            // row) keep all three.
            let count_is_single_value = items.iter().all(|i| {
                i.count
                    .as_ref()
                    .map(|c| c.avg == c.min && c.min == c.max)
                    .unwrap_or(true)
            });

            fn bold(s: &str) -> Cell {
                Cell::new(s).add_attribute(Attribute::Bold)
            }
            fn right(s: String) -> Cell {
                Cell::new(s).set_alignment(CellAlignment::Right)
            }

            let mut header = Vec::new();
            if show_cluster_size {
                header.push(bold("Cluster size"));
            }
            if show_length {
                header.push(bold("Length"));
            }
            if show_size {
                header.push(bold("Size"));
            }
            if show_duration {
                header.push(bold("Duration Avg"));
                header.push(bold("Duration Min"));
                header.push(bold("Duration Max"));
                header.push(bold("Duration Median"));
                header.push(bold("Duration p90"));
                header.push(bold("Duration p95"));
                header.push(bold("Duration p99"));
            }
            if show_count {
                if count_is_single_value {
                    header.push(bold("Count"));
                } else {
                    header.push(bold("Count Avg"));
                    header.push(bold("Count Min"));
                    header.push(bold("Count Max"));
                }
            }

            let mut tbl = Table::new();
            tbl.load_preset(NOTHING)
                .set_content_arrangement(ContentArrangement::Disabled)
                .set_header(header);

            for item in items.iter().sorted_by_key(|i| &i.config) {
                let mut record = Vec::new();
                if show_cluster_size {
                    record.push(right(
                        item.config
                            .as_ref()
                            .unwrap()
                            .cluster_size
                            .unwrap()
                            .to_string(),
                    ));
                }
                if show_length {
                    record.push(right(
                        item.config.as_ref().unwrap().length.unwrap().to_string(),
                    ));
                }
                if show_size {
                    record.push(right(
                        item.config.as_ref().unwrap().size.unwrap().to_string(),
                    ));
                }
                if show_duration {
                    let duration_cell = |d: Option<&Duration>| {
                        right(d.map(|d| format!("{d:.2?}")).unwrap_or_default())
                    };
                    record.push(duration_cell(item.duration.as_ref().map(|d| &d.avg)));
                    record.push(duration_cell(item.duration.as_ref().map(|d| &d.min)));
                    record.push(duration_cell(item.duration.as_ref().map(|d| &d.max)));
                    record.push(duration_cell(item.duration.as_ref().map(|d| &d.median)));
                    record.push(duration_cell(item.duration.as_ref().map(|d| &d.p90)));
                    record.push(duration_cell(item.duration.as_ref().map(|d| &d.p95)));
                    record.push(duration_cell(item.duration.as_ref().map(|d| &d.p99)));
                }
                if show_count {
                    let count_cell =
                        |c: Option<u64>| right(c.map(|c| format!("{c}")).unwrap_or_default());
                    if count_is_single_value {
                        record.push(count_cell(item.count.as_ref().map(|c| c.avg)));
                    } else {
                        record.push(count_cell(item.count.as_ref().map(|c| c.avg)));
                        record.push(count_cell(item.count.as_ref().map(|c| c.min)));
                        record.push(count_cell(item.count.as_ref().map(|c| c.max)));
                    }
                }
                tbl.add_row(record);
            }

            writeln!(f, "{tbl}")?;
        }

        Ok(())
    }
}

/// Cloud-mode run metadata collected by the buildspec and passed via environment variables.
/// All fields are optional — missing env vars produce `None` rather than failing the run.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunMetadata {
    /// The `golem-oss` commit SHA that was built and deployed.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub golem_oss_commit_sha: Option<String>,
    /// The `golem-cloud` (kubernetes manifests) commit SHA that was deployed.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub kubernetes_manifest_commit_sha: Option<String>,
    /// Number of Ready `worker-executor` pods observed at run start.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub observed_cluster_size: Option<u32>,
    /// Container image tag of the deployed `worker-executor`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub worker_executor_image_tag: Option<String>,
    /// Container image tag of the deployed `registry-service`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub registry_service_image_tag: Option<String>,
    /// Container image tag of the deployed `worker-service`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub worker_service_image_tag: Option<String>,
    /// Image digest of the deployed `worker-executor`, when the manifest pins
    /// one. A tag can be moved; the digest is what actually identifies the
    /// build a run tested, which is the whole point of recording it.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub worker_executor_image_digest: Option<String>,
    /// Image digest of the deployed `registry-service`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub registry_service_image_digest: Option<String>,
    /// Image digest of the deployed `worker-service`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub worker_service_image_digest: Option<String>,
    /// Aurora ACU capacity for the main (`golem_dev`) cluster at run start.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub aurora_acu_main: Option<f64>,
    /// Aurora ACU capacity for the indexed-storage cluster at run start.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub aurora_acu_indexed: Option<f64>,
    /// Aurora ACU capacity for the keyvalue-storage cluster at run start.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub aurora_acu_keyvalue: Option<f64>,
    /// Ready replica count for `worker-executor` at run start.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub worker_executor_replicas: Option<u32>,
    /// Ready replica count for `worker-service` at run start.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub worker_service_replicas: Option<u32>,
    /// Ready replica count for `registry-service` at run start.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub registry_service_replicas: Option<u32>,
    /// Ready replica count for `compilation-service` at run start.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub compilation_service_replicas: Option<u32>,
    /// Ready replica count for `debugging-service` at run start.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub debugging_service_replicas: Option<u32>,
    /// Free-form note from the `workflow_dispatch` trigger.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub note: Option<String>,
}

impl RunMetadata {
    /// Reads all `GOLEM_BENCH_*` environment variables and returns a populated
    /// `RunMetadata`.  Missing variables produce `None` for that field.
    pub fn from_env() -> Self {
        fn env_str(key: &str) -> Option<String> {
            std::env::var(key).ok().filter(|v| !v.is_empty())
        }
        fn env_u32(key: &str) -> Option<u32> {
            env_str(key).map(|v| {
                v.parse()
                    .unwrap_or_else(|_| panic!("{key} must be an unsigned integer, got {v:?}"))
            })
        }
        fn env_f64(key: &str) -> Option<f64> {
            env_str(key).map(|v| {
                v.parse()
                    .unwrap_or_else(|_| panic!("{key} must be a number, got {v:?}"))
            })
        }

        Self {
            golem_oss_commit_sha: env_str("GOLEM_BENCH_OSS_COMMIT_SHA"),
            kubernetes_manifest_commit_sha: env_str("GOLEM_BENCH_K8S_MANIFEST_COMMIT_SHA"),
            observed_cluster_size: env_u32("GOLEM_BENCH_OBSERVED_CLUSTER_SIZE"),
            worker_executor_image_tag: env_str("GOLEM_BENCH_WORKER_EXECUTOR_IMAGE_TAG"),
            registry_service_image_tag: env_str("GOLEM_BENCH_REGISTRY_SERVICE_IMAGE_TAG"),
            worker_service_image_tag: env_str("GOLEM_BENCH_WORKER_SERVICE_IMAGE_TAG"),
            worker_executor_image_digest: env_str("GOLEM_BENCH_WORKER_EXECUTOR_IMAGE_DIGEST"),
            registry_service_image_digest: env_str("GOLEM_BENCH_REGISTRY_SERVICE_IMAGE_DIGEST"),
            worker_service_image_digest: env_str("GOLEM_BENCH_WORKER_SERVICE_IMAGE_DIGEST"),
            aurora_acu_main: env_f64("GOLEM_BENCH_AURORA_ACU_MAIN"),
            aurora_acu_indexed: env_f64("GOLEM_BENCH_AURORA_ACU_INDEXED"),
            aurora_acu_keyvalue: env_f64("GOLEM_BENCH_AURORA_ACU_KEYVALUE"),
            worker_executor_replicas: env_u32("GOLEM_BENCH_WORKER_EXECUTOR_REPLICAS"),
            worker_service_replicas: env_u32("GOLEM_BENCH_WORKER_SERVICE_REPLICAS"),
            registry_service_replicas: env_u32("GOLEM_BENCH_REGISTRY_SERVICE_REPLICAS"),
            compilation_service_replicas: env_u32("GOLEM_BENCH_COMPILATION_SERVICE_REPLICAS"),
            debugging_service_replicas: env_u32("GOLEM_BENCH_DEBUGGING_SERVICE_REPLICAS"),
            note: env_str("GOLEM_BENCH_RUN_NOTE"),
        }
    }

    /// Returns `true` if every field is `None` (nothing was read from env).
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkSuiteResultCollection {
    pub runs: Vec<BenchmarkSuiteResult>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkRunner {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchmarkSource {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub repository: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub commit_sha: Option<String>,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none", default)]
    pub source_ref: Option<String>,
}

impl BenchmarkSource {
    pub fn validate_publication(&self) -> anyhow::Result<()> {
        use anyhow::ensure;
        ensure!(
            self.repository
                .as_ref()
                .is_some_and(|value| !value.trim().is_empty()),
            "publication requires a source repository"
        );
        ensure!(
            self.commit_sha.as_ref().is_some_and(
                |value| value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
            ),
            "publication requires a full source commit SHA"
        );
        ensure!(
            self.source_ref
                .as_ref()
                .is_some_and(|value| !value.trim().is_empty()),
            "publication requires a non-empty source ref"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkArtifact {
    pub path: String,
    pub sha256: String,
}

impl BenchmarkArtifact {
    pub fn from_path(path: &Path) -> anyhow::Result<Self> {
        use std::io::Read;
        let mut file = std::fs::File::open(path)?;
        let mut hash = Sha256::new();
        let mut buffer = [0u8; 65536];
        loop {
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            hash.update(&buffer[..count]);
        }
        Ok(Self {
            path: path.to_string_lossy().into_owned(),
            sha256: format!("{:x}", hash.finalize()),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkArtifacts {
    pub runner: BenchmarkArtifact,
    pub services: BTreeMap<String, BenchmarkArtifact>,
    pub fixtures: BTreeMap<String, BenchmarkArtifact>,
}

impl BenchmarkArtifacts {
    pub const SERVICE_EXECUTABLES: [(&'static str, &'static str); 5] = [
        (
            "golem-component-compilation-service",
            "golem-component-compilation-service",
        ),
        ("golem-worker-service", "golem-worker-service"),
        ("golem-worker-executor", "worker-executor"),
        ("golem-shard-manager", "golem-shard-manager"),
        ("golem-registry-service", "golem-registry-service"),
    ];

    /// Hash exact input files before running a suite. Missing inputs fail the
    /// suite rather than silently producing incomplete provenance.
    pub fn collect(
        runner: &Path,
        services: &BTreeMap<String, std::path::PathBuf>,
        fixtures: &BTreeMap<String, std::path::PathBuf>,
    ) -> anyhow::Result<Self> {
        let hash_all = |paths: &BTreeMap<String, std::path::PathBuf>| {
            paths
                .iter()
                .map(|(name, path)| Ok((name.clone(), BenchmarkArtifact::from_path(path)?)))
                .collect::<anyhow::Result<BTreeMap<_, _>>>()
        };
        Ok(Self {
            runner: BenchmarkArtifact::from_path(runner)?,
            services: hash_all(services)?,
            fixtures: hash_all(fixtures)?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkSuiteResult {
    /// Result format version. This producer writes schema 2 only.
    #[serde(deserialize_with = "deserialize_schema_version")]
    pub schema_version: u32,
    pub harness_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk_selection: Option<super::languages::SdkSelection>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub partitions: Vec<BenchmarkPartition>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suite_fingerprint: Option<String>,
    pub suite: String,
    pub environment: String,
    pub version: String,
    pub timestamp: jiff::Timestamp,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub runner: Option<BenchmarkRunner>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub source: Option<BenchmarkSource>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub artifacts: Option<BenchmarkArtifacts>,
    /// Suite-level run-id. Set in cloud mode to `bench-{run_id}` to allow
    /// cross-run correlation and garbage collection of orphaned state.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub run_id: Option<String>,
    /// Cloud-mode run metadata populated from `GOLEM_BENCH_*` environment variables.
    /// `None` in Spawned or Provided modes where cluster metadata is not available.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub run_metadata: Option<RunMetadata>,
    pub results: Vec<BenchmarkResult>,
}

/// Bump when the measurement lifecycle or common workload contract changes.
pub const HARNESS_VERSION: u32 = 3;

fn deserialize_schema_version<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    let version = u32::deserialize(deserializer)?;
    if version != 2 {
        return Err(D::Error::custom("benchmark schema_version must be 2"));
    }
    Ok(version)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeasurementEnvironment {
    pub runner_id: String,
    pub hardware_fingerprint: String,
    pub storage_profile: String,
    pub sockets_enabled: bool,
}

impl MeasurementEnvironment {
    /// Explicit provenance for a remote deployment; never substitute the load generator's CPU.
    pub fn remote_from_env() -> anyhow::Result<Self> {
        use anyhow::Context;
        let raw = std::env::var("GOLEM_BENCH_MEASUREMENT_ENVIRONMENT")
            .context("remote benchmarks require GOLEM_BENCH_MEASUREMENT_ENVIRONMENT JSON with runner_id, hardware_fingerprint, storage_profile and sockets_enabled from the measured deployment")?;
        Self::parse_remote(&raw)
    }

    pub fn parse_remote(raw: &str) -> anyhow::Result<Self> {
        use anyhow::{Context, ensure};
        let environment: Self = serde_json::from_str(raw)
            .context("invalid GOLEM_BENCH_MEASUREMENT_ENVIRONMENT JSON")?;
        ensure!(
            !environment.runner_id.trim().is_empty()
                && !environment.hardware_fingerprint.trim().is_empty()
                && !environment.storage_profile.trim().is_empty(),
            "remote measurement identity fields must not be empty"
        );
        Ok(environment)
    }

    pub fn for_mode(mode: &crate::config::benchmark::TestMode) -> anyhow::Result<Self> {
        if !matches!(mode, crate::config::benchmark::TestMode::Spawned { .. }) {
            return Self::remote_from_env();
        }
        let sys = System::new_all();
        Ok(Self {
            runner_id: format!("local-{}", std::env::consts::ARCH),
            hardware_fingerprint: Self::hardware_fingerprint(
                std::env::consts::ARCH,
                &sys.cpus()
                    .iter()
                    .map(|cpu| (cpu.vendor_id().to_string(), cpu.brand().to_string()))
                    .collect::<Vec<_>>(),
                sys.total_memory(),
            ),
            storage_profile: "postgres-kv-indexed-scheduler+filesystem-blob+sqlite-shard"
                .to_string(),
            sockets_enabled: benchmark_sockets_enabled(),
        })
    }

    pub fn series_key(&self, harness_version: u32, entry_version: u32) -> String {
        let tuple = serde_json::to_vec(&(
            harness_version,
            entry_version,
            &self.runner_id,
            &self.hardware_fingerprint,
            &self.storage_profile,
            self.sockets_enabled,
        ))
        .expect("series identity is serializable");
        format!("{:x}", Sha256::digest(tuple))
    }

    pub fn hardware_fingerprint(
        architecture: &str,
        cpus: &[(String, String)],
        memory_bytes: u64,
    ) -> String {
        // Match the whole-GiB reporting convention used by historical benchmark records.
        let memory_class_gib = (memory_bytes / (1024 * 1024 * 1024)).next_power_of_two();
        let description = serde_json::to_vec(&(architecture, cpus, memory_class_gib))
            .expect("hardware identity is serializable");
        format!("{:x}", Sha256::digest(description))
    }
}

/// The launcher and record share the operator's effective setting.
pub fn benchmark_sockets_enabled() -> bool {
    resolve_sockets_enabled(
        std::env::var("GOLEM_BENCH_SOCKETS_ENABLED").ok().as_deref(),
        std::env::var("GOLEM__OUTBOUND_SOCKETS__ENABLED")
            .ok()
            .as_deref(),
    )
}

fn resolve_sockets_enabled(benchmark_override: Option<&str>, native: Option<&str>) -> bool {
    benchmark_override.or(native).is_some_and(|value| {
        value
            .parse()
            .expect("the effective agent sockets setting must be true or false")
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RpcRoute {
    DirectBetweenExecutors,
    ThroughWorkerService,
}

impl<'de> Deserialize<'de> for RpcRoute {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match String::deserialize(deserializer)?.as_str() {
            "direct_between_executors" => Ok(Self::DirectBetweenExecutors),
            "through_worker_service" => Ok(Self::ThroughWorkerService),
            route => Err(D::Error::unknown_variant(
                route,
                &["direct_between_executors", "through_worker_service"],
            )),
        }
    }
}

/// Optional fields used by ceiling measurements in the same result record.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct CeilingMeasurement {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lower_bound: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_load: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spread: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limiting_component: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shape: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shard_manager_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rpc_route: Option<RpcRoute>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stores: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capacity: Option<BTreeMap<String, f64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub per_agent_memory_bytes: Option<u64>,
    /// Effective plan value. At or above
    /// [`EFFECTIVELY_UNLIMITED_STORAGE_LIMIT`](golem_common::base_model::account_usage::EFFECTIVELY_UNLIMITED_STORAGE_LIMIT),
    /// the plan has no disk limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub per_agent_disk_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub running_bound: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_bound: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pause_millis: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workload: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sdk: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_criterion: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub architecture: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub measured_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub measured_at: Option<jiff::Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence_interval: Option<[f64; 2]>,
}

impl BenchmarkSuiteResult {
    pub fn new(suite: &str) -> Self {
        let mut sys = System::new_all();
        sys.refresh_all();
        let mut environment = String::new();
        for (idx, cpu) in sys.cpus().iter().enumerate() {
            let _ = writeln!(
                &mut environment,
                "CPU #{idx}: vendor={} brand={}",
                cpu.vendor_id(),
                cpu.brand()
            );
        }
        let _ = writeln!(
            &mut environment,
            "Total memory: {} Gb",
            sys.total_memory() / 1024 / 1024 / 1024
        );
        let _ = writeln!(
            &mut environment,
            "System name={}, os={}, kernel={}, hostname={}",
            System::name().unwrap_or_default(),
            System::long_os_version().unwrap_or_default(),
            System::kernel_version().unwrap_or_default(),
            System::host_name().unwrap_or_default()
        );

        Self {
            schema_version: 2,
            harness_version: HARNESS_VERSION,
            sdk_selection: None,
            partitions: vec![],
            suite_fingerprint: None,
            suite: suite.to_string(),
            environment,
            version: golem_common::golem_version().to_string(),
            timestamp: jiff::Timestamp::now(),
            runner: None,
            source: None,
            artifacts: None,
            run_id: None,
            run_metadata: None,
            results: vec![],
        }
    }

    pub fn add(&mut self, result: BenchmarkResult) {
        if self.runner.is_none() {
            self.runner = Some(BenchmarkRunner {
                id: result.measurement_environment.runner_id.clone(),
                label: None,
            });
        }
        self.results.push(result);
    }

    /// Checks the selected result for the evidence required by a 7.2 ceiling.
    pub fn validate_ceiling(&self, entry_index: usize) -> anyhow::Result<&CeilingMeasurement> {
        use anyhow::{Context, ensure};

        let entry = self
            .results
            .get(entry_index)
            .with_context(|| format!("missing results[{entry_index}]"))?;
        let ceiling = entry.ceiling.as_ref().context("missing ceiling")?;
        ensure!(!self.version.trim().is_empty(), "missing version");
        ensure!(
            ceiling.value.is_some() != ceiling.lower_bound.is_some(),
            "exactly one of ceiling.value and ceiling.lower_bound is required"
        );
        let is_lower_bound = ceiling.lower_bound.is_some();
        ensure!(
            !is_lower_bound || ceiling.top_load.is_some(),
            "missing ceiling.top_load"
        );
        ensure!(ceiling.spread.is_some(), "missing ceiling.spread");
        [
            ("value", ceiling.value),
            ("lower_bound", ceiling.lower_bound),
            ("top_load", ceiling.top_load),
            ("spread", ceiling.spread),
        ]
        .into_iter()
        .try_for_each(|(field, value)| {
            ensure!(
                value.is_none_or(|value| value.is_finite() && value >= 0.0),
                "ceiling.{field} must be finite and nonnegative"
            );
            Ok(())
        })?;

        [
            ("limiting_component", &ceiling.limiting_component),
            ("shape", &ceiling.shape),
            ("architecture", &ceiling.architecture),
            ("shard_manager_mode", &ceiling.shard_manager_mode),
            ("workload", &ceiling.workload),
            ("sdk", &ceiling.sdk),
            ("service_criterion", &ceiling.service_criterion),
        ]
        .into_iter()
        .try_for_each(|(field, value)| {
            ensure!(
                value.as_ref().is_some_and(|value| !value.trim().is_empty()),
                "missing ceiling.{field}"
            );
            Ok(())
        })?;
        ensure!(
            matches!(
                ceiling.shape.as_deref(),
                Some("single" | "small" | "medium" | "large")
            ),
            "ceiling.shape must be 'single', 'small', 'medium', or 'large'"
        );
        let limiting_component = ceiling.limiting_component.as_deref();
        ensure!(
            if is_lower_bound {
                limiting_component == Some("none")
            } else {
                !limiting_component.is_some_and(|value| value.trim().eq_ignore_ascii_case("none"))
            },
            "ceiling.limiting_component must be 'none' for a lower bound and name the limit for a measured value"
        );
        ensure!(ceiling.rpc_route.is_some(), "missing ceiling.rpc_route");
        let memory_bytes = ceiling
            .per_agent_memory_bytes
            .context("missing ceiling.per_agent_memory_bytes")?;
        ensure!(
            memory_bytes > 0,
            "ceiling.per_agent_memory_bytes must be positive"
        );
        let disk_bytes = ceiling
            .per_agent_disk_bytes
            .context("missing ceiling.per_agent_disk_bytes")?;
        ensure!(
            disk_bytes > 0,
            "ceiling.per_agent_disk_bytes must be positive"
        );
        let running_bound = ceiling
            .running_bound
            .context("missing ceiling.running_bound")?;
        ensure!(running_bound > 0, "ceiling.running_bound must be positive");
        ensure!(
            ceiling.pending_bound.is_some(),
            "missing ceiling.pending_bound"
        );

        let stores = ceiling.stores.as_ref().context("missing ceiling.stores")?;
        let capacity = ceiling
            .capacity
            .as_ref()
            .context("missing ceiling.capacity")?;
        ensure!(!stores.is_empty(), "missing ceiling.stores.cache");
        ensure!(
            !capacity.is_empty(),
            "missing ceiling.capacity.executor_disk_read_bytes_per_second"
        );
        capacity.iter().try_for_each(|(key, value)| {
            ensure!(
                !key.trim().is_empty() && value.is_finite() && *value >= 0.0,
                "invalid ceiling.capacity.{key}"
            );
            Ok(())
        })?;
        stores.iter().try_for_each(|(role, store)| {
            ensure!(
                !role.trim().is_empty() && !store.trim().is_empty(),
                "invalid ceiling.stores.{role}"
            );
            if store.trim().eq_ignore_ascii_case("aurora") {
                let key = format!("aurora_acu_{role}");
                ensure!(
                    capacity.get(&key).is_some_and(|value| *value > 0.0),
                    "ceiling.capacity.{key} must be positive for Aurora"
                );
            }
            Ok(())
        })?;
        ensure!(stores.contains_key("cache"), "missing ceiling.stores.cache");
        ensure!(
            stores
                .iter()
                .any(|(role, store)| role != "cache" && role != "blob" && store != "none"),
            "ceiling.stores must include a state store"
        );
        let blob = stores.get("blob").context("missing ceiling.stores.blob")?;
        ensure!(blob != "none", "ceiling.stores.blob must not be 'none'");
        [
            "executor_disk_read_bytes_per_second",
            "executor_disk_write_bytes_per_second",
            "executor_disk_read_iops",
            "executor_disk_write_iops",
        ]
        .into_iter()
        .try_for_each(|key| {
            ensure!(
                capacity.get(key).is_some_and(|value| *value > 0.0),
                "ceiling.capacity.{key} must be positive"
            );
            Ok(())
        })?;
        Ok(ceiling)
    }

    /// Forms one complete run without pooling samples or replacing entry provenance.
    pub fn merge_partials(
        suite: &BenchmarkSuite,
        mode: &crate::config::benchmark::TestMode,
        partials: Vec<Self>,
    ) -> anyhow::Result<Self> {
        use anyhow::{bail, ensure};
        let first = partials
            .first()
            .ok_or_else(|| anyhow::anyhow!("no partial results"))?;
        let fingerprint = suite.fingerprint();
        let selected;
        let suite = if let Some(selection) = &first.sdk_selection {
            selection.validate()?;
            selected = suite.select_sdks(selection);
            &selected
        } else {
            suite
        };
        suite.validate_entry_names()?;
        let mut expected = BTreeMap::new();
        let mut expected_partitions = BTreeSet::new();
        for item in &suite.benchmarks {
            let partition = item
                .partition
                .ok_or_else(|| anyhow::anyhow!("{} has no partition", item.name))?;
            expected_partitions.insert(partition);
            let name = if item.disable_compilation_cache.unwrap_or_default() {
                format!("{}-no-cache", item.name)
            } else {
                item.name.clone()
            };
            let runs = item.runs(mode);
            ensure!(!runs.is_empty(), "{name} has no workload configurations");
            for config in runs {
                let key = serde_json::to_string(&(&name, config))?;
                ensure!(
                    expected
                        .insert(key, (partition, item.version, item.iterations))
                        .is_none(),
                    "duplicate expanded suite entry {name}"
                );
            }
        }
        first
            .source
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("partial results require source provenance"))?
            .validate_publication()?;
        ensure!(
            first.run_id.as_ref().is_some_and(|id| !id.is_empty()),
            "partial results require a common run ID"
        );
        let mut merged = first.clone();
        merged.results.clear();
        merged.partitions.clear();
        merged.environment.clear();
        let mut seen_partitions = BTreeSet::new();
        let mut seen_entries = BTreeSet::new();
        let mut artifacts = first
            .artifacts
            .clone()
            .ok_or_else(|| anyhow::anyhow!("partial results require artifact provenance"))?;
        for partial in &partials {
            ensure!(
                partial.sdk_selection == first.sdk_selection,
                "SDK selection mismatch"
            );
            ensure!(
                partial.schema_version == 2 && partial.harness_version == first.harness_version,
                "schema or harness mismatch"
            );
            ensure!(
                partial.suite == suite.name
                    && partial.suite_fingerprint.as_ref() == Some(&fingerprint),
                "suite definition mismatch"
            );
            ensure!(
                partial.source == first.source && partial.version == first.version,
                "source mismatch"
            );
            ensure!(
                partial.run_id == first.run_id && partial.timestamp == first.timestamp,
                "logical run mismatch"
            );
            ensure!(
                partial.runner == first.runner
                    && partial.runner.as_ref().is_some_and(|r| !r.id.is_empty()),
                "runner mismatch"
            );
            ensure!(
                partial.run_metadata == first.run_metadata,
                "run metadata mismatch"
            );
            ensure!(
                partial.partitions.len() == 1,
                "expected one partition per partial result"
            );
            let partition = partial.partitions[0];
            ensure!(
                expected_partitions.contains(&partition) && seen_partitions.insert(partition),
                "unexpected or duplicate partition"
            );
            let provenance = partial
                .artifacts
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("missing artifact provenance"))?;
            if matches!(mode, crate::config::benchmark::TestMode::Spawned { .. }) {
                ensure!(
                    BenchmarkArtifacts::SERVICE_EXECUTABLES
                        .iter()
                        .all(|(name, _)| provenance.services.contains_key(*name)),
                    "missing service provenance"
                );
            }
            ensure!(
                suite
                    .select_partition(partition)?
                    .fixture_names()
                    .iter()
                    .all(|name| provenance.fixtures.contains_key(*name)),
                "missing fixture provenance"
            );
            ensure!(
                provenance.runner == artifacts.runner && provenance.services == artifacts.services,
                "binary provenance mismatch"
            );
            for (name, fixture) in &provenance.fixtures {
                if let Some(previous) = artifacts.fixtures.insert(name.clone(), fixture.clone()) {
                    ensure!(
                        previous == *fixture,
                        "conflicting fixture provenance for {name}"
                    );
                }
            }
            let _ = writeln!(
                &mut merged.environment,
                "{partition:?}: {}",
                partial.environment
            );
            for entry in &partial.results {
                ensure!(
                    entry.measurement_environment.runner_id == partial.runner.as_ref().unwrap().id,
                    "entry runner mismatch"
                );
                ensure!(
                    entry.series_key
                        == entry
                            .measurement_environment
                            .series_key(partial.harness_version, entry.entry_version),
                    "invalid series key for {}",
                    entry.name
                );
                ensure!(
                    !entry
                        .measurement_environment
                        .hardware_fingerprint
                        .is_empty()
                        && !entry.measurement_environment.storage_profile.is_empty(),
                    "missing measurement identity"
                );
                ensure!(
                    !entry.results.is_empty() && entry.runs.len() == entry.results.len(),
                    "missing configurations for {}",
                    entry.name
                );
                let declared: BTreeSet<_> = entry
                    .runs
                    .iter()
                    .map(serde_json::to_string)
                    .collect::<Result<_, _>>()?;
                let actual: BTreeSet<_> = entry
                    .results
                    .iter()
                    .map(|r| serde_json::to_string(&r.run_config))
                    .collect::<Result<_, _>>()?;
                ensure!(
                    declared == actual && actual.len() == entry.results.len(),
                    "configuration mismatch for {}",
                    entry.name
                );
                for result in &entry.results {
                    let key = serde_json::to_string(&(&entry.name, &result.run_config))?;
                    let Some(&(owner, version, iterations)) = expected.get(&key) else {
                        bail!("unexpected entry {}", entry.name)
                    };
                    ensure!(
                        owner == partition
                            && version == entry.entry_version
                            && iterations == entry.iterations,
                        "entry contract mismatch for {}",
                        entry.name
                    );
                    ensure!(
                        seen_entries.insert(key),
                        "duplicate expanded entry {}",
                        entry.name
                    );
                    ensure!(
                        result.iteration_results.len() == iterations
                            && result
                                .iteration_results
                                .iter()
                                .enumerate()
                                .all(|(index, evidence)| evidence.index == index),
                        "incomplete iteration evidence for {}",
                        entry.name
                    );
                    for iteration in &result.iteration_results {
                        iteration.validate()?;
                    }
                }
                merged.results.push(entry.clone());
            }
        }
        ensure!(
            seen_partitions == expected_partitions && seen_entries.len() == expected.len(),
            "missing partitions or expanded entries"
        );
        merged.partitions = seen_partitions.into_iter().collect();
        merged.artifacts = Some(artifacts);
        Ok(merged)
    }

    /// Combines repeated executions of one density cell without losing iteration evidence.
    pub fn merge_iterations(inputs: Vec<Self>) -> anyhow::Result<Self> {
        use anyhow::ensure;
        let first = inputs
            .first()
            .ok_or_else(|| anyhow::anyhow!("no iterations"))?;
        ensure!(
            first.results.len() == 1 && first.results[0].results.len() == 1,
            "iteration merge requires one entry and one configuration"
        );
        let template = &first.results[0];
        let mut merged = first.clone();
        let mut result = BenchmarkRunResult::new(template.results[0].run_config.clone());
        let mut executions = BTreeSet::new();
        for input in &inputs {
            ensure!(
                executions.insert((&input.run_id, input.timestamp)),
                "duplicate execution identity in iteration inputs"
            );
            ensure!(
                input.schema_version == 2
                    && input.harness_version == first.harness_version
                    && input.source == first.source
                    && input.artifacts == first.artifacts
                    && input.runner == first.runner
                    && input.sdk_selection == first.sdk_selection
                    && input.suite == first.suite,
                "iteration source, harness or artifact mismatch"
            );
            ensure!(
                input.results.len() == 1,
                "expected one entry per iteration file"
            );
            let entry = &input.results[0];
            ensure!(
                entry.name == template.name
                    && entry.entry_version == template.entry_version
                    && entry.ceiling == template.ceiling
                    && entry.series_key == template.series_key
                    && entry.measurement_environment == template.measurement_environment
                    && entry.runs == template.runs
                    && entry.results.len() == 1,
                "iteration entry mismatch"
            );
            let run = &entry.results[0];
            for reason in &run.invalid_reasons {
                if !result.invalid_reasons.contains(reason) {
                    result.invalid_reasons.push(reason.clone());
                }
            }
            ensure!(
                run.run_config == result.run_config
                    && entry.iterations > 0
                    && run.iteration_results.len() == entry.iterations
                    && run
                        .iteration_results
                        .iter()
                        .enumerate()
                        .all(|(index, item)| item.index == index),
                "iteration configuration or evidence mismatch"
            );
            for item in &run.iteration_results {
                for (key, values) in &item.duration_samples {
                    let samples = values
                        .iter()
                        .map(|millis| {
                            ensure!(
                                millis.is_finite() && *millis >= 0.0,
                                "invalid duration sample"
                            );
                            // The maximum valid duration rounds up at the f64 millisecond boundary.
                            if *millis == Duration::MAX.as_secs_f64() * 1000.0 {
                                return Ok(Duration::MAX);
                            }
                            Duration::try_from_secs_f64(*millis / 1000.0)
                                .map_err(anyhow::Error::from)
                        })
                        .collect::<anyhow::Result<Vec<_>>>()?;
                    if !samples.is_empty() {
                        result
                            .duration_results
                            .entry(key.clone())
                            .or_default()
                            .add_iteration(&samples);
                    }
                }
                for (key, samples) in &item.count_samples {
                    if !samples.is_empty() {
                        result
                            .count_results
                            .entry(key.clone())
                            .or_default()
                            .add_iteration(samples);
                    }
                }
                let mut item = item.clone();
                item.index = result.iteration_results.len();
                result.iteration_results.push(item);
            }
            for (key, failure) in &run.failures {
                ensure!(
                    failure.per_iteration.iter().map(Vec::len).sum::<usize>() as u64
                        == failure.count,
                    "missing failure details"
                );
                for messages in &failure.per_iteration {
                    result
                        .failures
                        .entry(key.clone())
                        .or_default()
                        .add_iteration(messages);
                }
            }
        }
        merged.results[0].iterations = result.iteration_results.len();
        merged.results[0].results = vec![result];
        Ok(merged)
    }

    /// Total number of failed attempts recorded by every benchmark in the
    /// suite. Non-zero means the run must not be read as a clean measurement.
    pub fn failure_count(&self) -> u64 {
        self.results.iter().map(|r| r.failure_count()).sum()
    }

    pub fn invalid_count(&self) -> usize {
        self.results
            .iter()
            .map(|entry| {
                entry
                    .results
                    .iter()
                    .filter(|run| !run.invalid_reasons.is_empty())
                    .count()
            })
            .sum()
    }

    pub fn view(&self) -> BenchmarkSuiteResultView {
        BenchmarkSuiteResultView {
            suite: self.suite.clone(),
            environment: self.environment.clone(),
            timestamp: self.timestamp,
            results: self.results.iter().map(|r| r.view()).collect(),
        }
    }

    pub fn save_to_json(&self, path: &Path) -> anyhow::Result<()> {
        let collection = BenchmarkSuiteResultCollection {
            runs: vec![self.clone()],
        };
        let json = serde_json::to_string_pretty(&collection)?;
        std::fs::write(path, json)?;
        Ok(())
    }

    pub fn add_to_json(&self, path: &Path) -> anyhow::Result<()> {
        let collection = if path.exists() {
            let existing_raw = std::fs::read_to_string(path)?;
            let mut collection: BenchmarkSuiteResultCollection =
                serde_json::from_str(&existing_raw)?;
            collection.runs.push(self.clone());
            collection
        } else {
            BenchmarkSuiteResultCollection {
                runs: vec![self.clone()],
            }
        };
        let json = serde_json::to_string_pretty(&collection)?;
        std::fs::write(path, json)?;
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct BenchmarkSuiteResultView {
    pub suite: String,
    pub environment: String,
    pub timestamp: jiff::Timestamp,
    pub results: Vec<BenchmarkResultView>,
}

impl BenchmarkSuiteResultView {
    /// The banner printed before and after the per-benchmark output whenever
    /// any benchmark recorded a failed attempt. It is repeated at the end
    /// because the end of the log is what a reader of a long CI run sees.
    fn write_failure_banner(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let failed: Vec<_> = self
            .results
            .iter()
            .filter(|r| r.failure_count() > 0)
            .collect();
        if failed.is_empty() {
            return Ok(());
        }
        let total: u64 = failed.iter().map(|r| r.failure_count()).sum();
        writeln!(
            f,
            "{}",
            format!(
                "FAILURES: {total} failed attempts in {} of {} benchmarks; \
                 the measurements below are not clean",
                failed.len(),
                self.results.len()
            )
            .red()
            .bold()
        )?;
        for result in failed {
            writeln!(
                f,
                "{}",
                format!(
                    "  {}: {} failed attempts",
                    result.name,
                    result.failure_count()
                )
                .red()
            )?;
        }
        writeln!(f)
    }
}

impl Display for BenchmarkSuiteResultView {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        writeln!(f, "{}: {}", "Benchmark suite".bold(), self.suite)?;
        writeln!(f, "{}: {}", "Ran at         ".bold(), self.timestamp)?;
        writeln!(f, "{}\n{}", "Environment".bold(), self.environment)?;

        writeln!(f)?;
        self.write_failure_banner(f)?;
        for result in &self.results {
            writeln!(f, "{} '{}'", "Benchmark".bold(), result.name)?;
            writeln!(f, "{}", result.description.blue())?;
            writeln!(f)?;
            writeln!(f, "{}", result)?;
        }
        self.write_failure_banner(f)?;

        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkResult {
    pub name: String,
    pub entry_version: u32,
    pub iterations: usize,
    pub series_key: String,
    pub measurement_environment: MeasurementEnvironment,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub ceiling: Option<CeilingMeasurement>,
    pub description: String,
    pub runs: Vec<RunConfig>,
    pub results: Vec<BenchmarkRunResult>,
    /// Suite-level run-id. Set in cloud mode to `bench-{run_id}` to allow
    /// cross-run correlation and garbage collection of orphaned state.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub run_id: Option<String>,
}

impl BenchmarkResult {
    pub fn primary_only(&mut self) {
        for run_result in &mut self.results {
            run_result.keep_primary_only();
        }
    }

    pub fn drop_details(&mut self) {
        for run_result in &mut self.results {
            run_result.drop_details();
        }
    }

    pub fn drop_zero_counts(&mut self, retain_selected: bool) {
        for run_result in &mut self.results {
            run_result.drop_zero_counts(retain_selected);
        }
    }

    pub fn failure_count(&self) -> u64 {
        self.results.iter().map(|r| r.failure_count()).sum()
    }

    pub fn invalid_count(&self) -> usize {
        self.results
            .iter()
            .filter(|run| !run.invalid_reasons.is_empty())
            .count()
    }

    pub fn view(&self) -> BenchmarkResultView {
        let show_cluster_size = self.runs.iter().map(|c| c.cluster_size).unique().count() > 1;
        let show_size = self.runs.iter().map(|c| c.size).unique().count() > 1;
        let show_length = self.runs.iter().map(|c| c.length).unique().count() > 1;
        let show_config = true;

        let mut all_keys = Vec::new();
        for res in &self.results {
            all_keys.extend(res.count_results.keys().cloned());
            all_keys.extend(res.duration_results.keys().cloned());
        }
        all_keys.sort();
        all_keys.dedup();

        let mut results: HashMap<ResultKey, Vec<BenchmarkResultItemView>> = HashMap::new();

        for key in all_keys {
            for result in self
                .results
                .iter()
                .filter(|result| result.invalid_reasons.is_empty())
            {
                let config = RunConfigView {
                    cluster_size: if show_cluster_size {
                        Some(result.run_config.cluster_size)
                    } else {
                        None
                    },
                    size: if show_size {
                        Some(result.run_config.size)
                    } else {
                        None
                    },
                    length: if show_length {
                        Some(result.run_config.length)
                    } else {
                        None
                    },
                };

                let item = BenchmarkResultItemView {
                    config: if show_config { Some(config) } else { None },
                    duration: result.duration_results.get(&key).map(|d| d.into()),
                    count: result.count_results.get(&key).map(|c| c.into()),
                };

                if item.duration.is_some() || item.count.is_some() {
                    let items = results.entry(key.clone()).or_default();
                    items.push(item);
                }
            }
        }

        let mut failures = Vec::new();
        let mut invalid_runs = Vec::new();
        for result in &self.results {
            let config = RunConfigView {
                cluster_size: if show_cluster_size {
                    Some(result.run_config.cluster_size)
                } else {
                    None
                },
                size: if show_size {
                    Some(result.run_config.size)
                } else {
                    None
                },
                length: if show_length {
                    Some(result.run_config.length)
                } else {
                    None
                },
            };
            if !result.invalid_reasons.is_empty() {
                invalid_runs.push(InvalidRunView {
                    config: config.clone(),
                    reasons: result.invalid_reasons.clone(),
                });
            }
            for (key, failure) in result.failures.iter().sorted_by_key(|(k, _)| (*k).clone()) {
                failures.push(FailureView {
                    config: config.clone(),
                    key: key.clone(),
                    count: failure.count,
                    samples: failure.samples.clone(),
                });
            }
        }

        BenchmarkResultView {
            name: self.name.clone(),
            description: self.description.clone(),
            results,
            failures,
            invalid_runs,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkRunResult {
    pub run_config: RunConfig,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invalid_reasons: Vec<InvalidReason>,
    /// One record per requested iteration; lifecycle failures remain separate.
    pub iteration_results: Vec<IterationResult>,
    #[serde(skip_serializing_if = "HashMap::is_empty", default)]
    pub duration_results: HashMap<ResultKey, DurationResult>,
    #[serde(skip_serializing_if = "HashMap::is_empty", default)]
    pub count_results: HashMap<ResultKey, CountResult>,
    #[serde(skip_serializing_if = "HashMap::is_empty", default)]
    pub failures: HashMap<ResultKey, FailureResult>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IterationResult {
    pub index: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invalid_reasons: Vec<InvalidReason>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub non_measurements: HashMap<ResultKey, super::NonMeasurement>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
    /// Durations in milliseconds, matching the aggregate duration encoding.
    pub duration_samples: HashMap<ResultKey, Vec<f64>>,
    pub count_samples: HashMap<ResultKey, Vec<u64>>,
    pub failures: HashMap<ResultKey, Vec<String>>,
}

impl IterationResult {
    pub fn validate(&self) -> anyhow::Result<()> {
        for (key, status) in &self.non_measurements {
            anyhow::ensure!(
                !status.reason().trim().is_empty(),
                "non-measurement requires a reason"
            );
            anyhow::ensure!(
                !self.duration_samples.contains_key(key) && !self.count_samples.contains_key(key),
                "non-measurement cannot contain numeric samples"
            );
            if matches!(status, super::NonMeasurement::Invalid { .. }) {
                anyhow::ensure!(
                    self.failures
                        .get(key)
                        .is_some_and(|failures| !failures.is_empty()),
                    "invalid measurement requires failure evidence"
                );
            }
        }
        Ok(())
    }
}

impl BenchmarkRunResult {
    pub fn new(run_config: RunConfig) -> Self {
        Self {
            run_config,
            invalid_reasons: Vec::new(),
            iteration_results: Vec::new(),
            duration_results: HashMap::new(),
            count_results: HashMap::new(),
            failures: HashMap::new(),
        }
    }

    pub fn keep_primary_only(&mut self) {
        self.duration_results.retain(|key, _| key.primary);
        self.count_results.retain(|key, _| key.primary);
    }

    pub fn failure_count(&self) -> u64 {
        self.failures.values().map(|f| f.count).sum()
    }

    pub fn drop_zero_counts(&mut self, retain_selected: bool) {
        self.count_results
            .retain(|key, result| result.max > 0 || (retain_selected && key.primary));
    }

    pub fn drop_details(&mut self) {
        for duration_result in self.duration_results.values_mut() {
            duration_result.drop_details();
        }
        for count_result in self.count_results.values_mut() {
            count_result.drop_details();
        }
    }

    pub fn add(&mut self, record: BenchmarkRecorder) {
        for reason in record.invalid_reasons() {
            if !self.invalid_reasons.contains(&reason) {
                self.invalid_reasons.push(reason);
            }
        }
        for (key, durations) in record.durations() {
            if durations.is_empty() {
                continue;
            }

            let results = self.duration_results.entry(key.clone()).or_default();
            results.add_iteration(&durations);
        }

        for (key, counts) in record.counts() {
            if counts.is_empty() {
                continue;
            }

            let results = self.count_results.entry(key.clone()).or_default();
            results.add_iteration(&counts);
        }

        for (key, messages) in record.failures() {
            if messages.is_empty() {
                continue;
            }

            let results = self.failures.entry(key.clone()).or_default();
            results.add_iteration(&messages);
        }
    }

    pub fn add_iteration(&mut self, index: usize, recorder: BenchmarkRecorder) {
        self.iteration_results.push(IterationResult {
            index,
            invalid_reasons: recorder.invalid_reasons(),
            non_measurements: recorder.non_measurements(),
            skipped: None,
            duration_samples: recorder
                .durations()
                .into_iter()
                .map(|(key, values)| {
                    (
                        key,
                        values
                            .into_iter()
                            .map(|value| value.as_secs_f64() * 1000.0)
                            .collect(),
                    )
                })
                .collect(),
            count_samples: recorder.counts(),
            failures: recorder.failures(),
        });
        self.add(recorder);
    }

    pub fn skip_iterations(&mut self, iterations: usize, reason: &str) {
        self.iteration_results
            .extend((0..iterations).map(|index| IterationResult {
                index,
                invalid_reasons: Vec::new(),
                non_measurements: HashMap::new(),
                skipped: Some(reason.to_string()),
                duration_samples: HashMap::new(),
                count_samples: HashMap::new(),
                failures: HashMap::new(),
            }));
    }
}

#[cfg(test)]
mod tests;
