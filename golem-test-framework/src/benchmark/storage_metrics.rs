use super::{BenchmarkRecorder, ResultKey};
use crate::components::worker_executor_cluster::WorkerExecutorCluster;
use anyhow::{Context, bail, ensure};
use golem_service_support::metrics::catalog;
use std::collections::BTreeMap;
use std::time::Duration;

const METRIC: &str = "golem_storage_logical_operations_total";

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct StorageOperation {
    pub kind: String,
    pub operation: String,
    pub service: String,
    pub api: String,
    pub entity: String,
}

#[derive(Debug, Clone)]
struct ExecutorSnapshot {
    generation: u64,
    counters: BTreeMap<StorageOperation, u64>,
}

#[derive(Debug, Clone, Default)]
pub struct StorageSnapshot {
    executors: BTreeMap<String, ExecutorSnapshot>,
}

impl StorageSnapshot {
    /// Missing baseline (or a changed spawned generation) means counts since
    /// process start. Disappearing members/series and same-generation decreases
    /// fail closed instead of looking like a zero-operation phase.
    pub fn delta(
        &self,
        previous: Option<&Self>,
    ) -> anyhow::Result<BTreeMap<StorageOperation, u64>> {
        let mut delta = BTreeMap::new();
        if let Some(previous) = previous {
            ensure!(
                previous.executors.keys().eq(self.executors.keys()),
                "metrics cluster membership changed"
            );
        }
        for (endpoint, current) in &self.executors {
            let before = previous
                .and_then(|snapshot| snapshot.executors.get(endpoint))
                .filter(|snapshot| snapshot.generation == current.generation);
            if let Some(before) = before {
                ensure!(
                    before
                        .counters
                        .keys()
                        .all(|key| current.counters.contains_key(key)),
                    "storage counter disappeared at {endpoint}"
                );
            }
            for (key, value) in &current.counters {
                let old = before
                    .and_then(|snapshot| snapshot.counters.get(key))
                    .copied()
                    .unwrap_or(0);
                let count = value
                    .checked_sub(old)
                    .context("storage counter decreased without a process restart")?;
                let total = delta.entry(key.clone()).or_insert(0u64);
                *total = total
                    .checked_add(count)
                    .context("storage counter sum overflow")?;
            }
        }
        Ok(delta)
    }

    /// Explicit selections retain zero calls too. Names must include enough
    /// labels to identify the selected operation; scrapes are coarse windows,
    /// not proof of foreground/background causal ownership.
    pub fn record_delta(
        &self,
        previous: Option<&Self>,
        recorder: &BenchmarkRecorder,
        selected: &[(StorageOperation, ResultKey)],
    ) -> anyhow::Result<()> {
        let delta = self.delta(previous)?;
        for (operation, key) in selected {
            recorder.count(key, delta.get(operation).copied().unwrap_or(0));
        }
        Ok(())
    }
}

pub struct StorageMetricsClient {
    client: reqwest::Client,
}

/// A recovery measurement compares two scrapes of one executor process.
#[derive(Debug)]
pub struct RecoverySnapshot {
    endpoint: String,
    generation: u64,
    counts: RecoveryCounts,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RecoveryCounts {
    pub initial_entries: u64,
    pub snapshot_entries: u64,
    pub compilations: u64,
    pub filesystem_restored: u64,
    pub filesystem_failed: u64,
}

impl RecoverySnapshot {
    pub fn delta(&self, before: &Self) -> anyhow::Result<RecoveryCounts> {
        ensure!(
            (self.endpoint.as_str(), self.generation)
                == (before.endpoint.as_str(), before.generation),
            "executor changed during the recovery window"
        );
        let delta = |after: u64, before| {
            after
                .checked_sub(before)
                .context("recovery metric decreased")
        };
        Ok(RecoveryCounts {
            initial_entries: delta(self.counts.initial_entries, before.counts.initial_entries)?,
            snapshot_entries: delta(self.counts.snapshot_entries, before.counts.snapshot_entries)?,
            compilations: delta(self.counts.compilations, before.counts.compilations)?,
            filesystem_restored: delta(
                self.counts.filesystem_restored,
                before.counts.filesystem_restored,
            )?,
            filesystem_failed: delta(
                self.counts.filesystem_failed,
                before.counts.filesystem_failed,
            )?,
        })
    }
}

impl StorageMetricsClient {
    pub fn new(timeout: Duration) -> anyhow::Result<Self> {
        Ok(Self {
            client: reqwest::Client::builder().timeout(timeout).build()?,
        })
    }

    /// Every member must scrape successfully. Call outside the timed protocol
    /// reader, and take the first snapshot after restart as a fresh baseline.
    pub async fn snapshot(
        &self,
        cluster: &dyn WorkerExecutorCluster,
    ) -> anyhow::Result<StorageSnapshot> {
        let executors = cluster.to_vec();
        ensure!(
            !executors.is_empty(),
            "storage metrics require spawned executors"
        );
        let mut snapshot = StorageSnapshot::default();
        for executor in executors {
            let (url, generation, body) = self.scrape(executor.as_ref()).await?;
            ensure!(
                snapshot
                    .executors
                    .insert(
                        url,
                        ExecutorSnapshot {
                            generation,
                            counters: parse_counters(&body)?
                        }
                    )
                    .is_none(),
                "duplicate executor metrics endpoint"
            );
        }
        Ok(snapshot)
    }

    pub async fn recovery_snapshot(
        &self,
        cluster: &dyn WorkerExecutorCluster,
        filesystem_enabled: bool,
    ) -> anyhow::Result<RecoverySnapshot> {
        let executors = cluster.to_vec();
        let [executor] = executors.as_slice() else {
            bail!("recovery metrics require exactly one spawned executor");
        };
        let (endpoint, generation, body) = self.scrape(executor.as_ref()).await?;
        Ok(RecoverySnapshot {
            endpoint,
            generation,
            counts: parse_recovery_counts(&body, filesystem_enabled)?,
        })
    }

    pub async fn recovery_residency(
        &self,
        cluster: &dyn WorkerExecutorCluster,
    ) -> anyhow::Result<(u64, u64, u64)> {
        let executors = cluster.to_vec();
        let [executor] = executors.as_slice() else {
            bail!("recovery metrics require exactly one spawned executor");
        };
        let (_, _, body) = self.scrape(executor.as_ref()).await?;
        check_response(&body)?;
        let labelled = |name| -> anyhow::Result<u64> {
            let mut values = body.lines().filter_map(|line| {
                let (sample, value) = line.split_once(' ')?;
                sample
                    .strip_prefix(name)
                    .filter(|suffix| suffix.starts_with('{'))?;
                Some(value)
            });
            let value = values.next().with_context(|| format!("missing {name}"))?;
            ensure!(values.next().is_none(), "multiple executors in {name}");
            Ok(value.trim().parse()?)
        };
        let eviction = format!(
            r#"{}{{class="LoadedIdle"}} "#,
            catalog::WORKER_EVICTION_TOTAL.def.name
        );
        let evictions = body
            .lines()
            .find_map(|line| line.strip_prefix(&eviction))
            .map(str::parse)
            .transpose()?
            .unwrap_or_default();
        Ok((
            labelled(catalog::WORKER_MEMORY_RESIDENT_COUNT.def.name)?,
            labelled(catalog::WORKER_MEMORY_POOL_USED_BYTES.def.name)?,
            evictions,
        ))
    }

    /// GOL-2350 benchmark branch: the runtime image counters of the only executor, by sample
    /// name with labels, and the executor generation they belong to.
    pub async fn runtime_image_counters(
        &self,
        cluster: &dyn WorkerExecutorCluster,
    ) -> anyhow::Result<(u64, BTreeMap<String, u64>)> {
        let executors = cluster.to_vec();
        let [executor] = executors.as_slice() else {
            bail!("recovery metrics require exactly one spawned executor");
        };
        let (_, generation, body) = self.scrape(executor.as_ref()).await?;
        check_response(&body)?;
        let mut counters = BTreeMap::new();
        for line in body.lines() {
            if let Some((sample, value)) = line.split_once(' ')
                && sample.starts_with("golem_runtime_image_")
            {
                counters.insert(sample.to_string(), value.trim().parse::<f64>()? as u64);
            }
        }
        Ok((generation, counters))
    }

    async fn scrape(
        &self,
        executor: &dyn crate::components::worker_executor::WorkerExecutor,
    ) -> anyhow::Result<(String, u64, String)> {
        let (url, generation) = executor
            .metrics_endpoint()
            .context("storage metrics require spawned executors")?;
        let body = self
            .client
            .get(&url)
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;
        ensure!(
            executor.metrics_endpoint() == Some((url.clone(), generation)),
            "executor restarted during metrics scrape"
        );
        Ok((url, generation, body))
    }
}

fn check_response(body: &str) -> anyhow::Result<()> {
    ensure!(
        body.lines().any(|line| {
            line.strip_prefix(catalog::EXECUTOR_BUILD_INFO.def.name)
                .is_some_and(|suffix| suffix.starts_with('{'))
        }),
        "scrape is not a complete executor metrics response"
    );
    Ok(())
}

fn parse_recovery_counts(body: &str, filesystem_enabled: bool) -> anyhow::Result<RecoveryCounts> {
    check_response(body)?;
    let replay = catalog::REPLAY_METADATA_SCAN_ENTRIES_TOTAL.def.name;
    let compile = catalog::COMPILATION_TIME_SECONDS.def.name;
    let restore = catalog::FILESYSTEM_SNAPSHOT_RESTORE_SECONDS.def.name;
    let sample = |key: &str| -> anyhow::Result<Option<u64>> {
        let mut matches = body.lines().filter_map(|line| {
            let (sample, value) = line.split_once(' ')?;
            (sample == key).then_some(value)
        });
        let count = matches
            .next()
            .map(|value| value.trim().parse())
            .transpose()
            .with_context(|| format!("invalid recovery count in {key}"))?;
        ensure!(matches.next().is_none(), "duplicate recovery count {key}");
        Ok(count)
    };
    let initial = sample(&format!(r#"{replay}{{start="initial"}}"#))?;
    let snapshot = sample(&format!(r#"{replay}{{start="snapshot"}}"#))?;
    ensure!(initial.is_some() || snapshot.is_some(), "missing {replay}");
    let restored = sample(&format!(r#"{restore}_count{{outcome="restored"}}"#))?;
    let failed = sample(&format!(r#"{restore}_count{{outcome="failed"}}"#))?;
    if filesystem_enabled {
        ensure!(
            restored.is_some() && failed.is_some(),
            "missing {restore} outcome"
        );
    }
    Ok(RecoveryCounts {
        initial_entries: initial.unwrap_or_default(),
        snapshot_entries: snapshot.unwrap_or_default(),
        compilations: sample(&format!("{compile}_count"))?
            .with_context(|| format!("missing {compile}"))?,
        filesystem_restored: restored.unwrap_or_default(),
        filesystem_failed: failed.unwrap_or_default(),
    })
}

fn parse_counters(body: &str) -> anyhow::Result<BTreeMap<StorageOperation, u64>> {
    check_response(body)?;
    let mut counters = BTreeMap::new();
    for line in body.lines().filter(|line| line.starts_with(METRIC)) {
        let suffix = &line[METRIC.len()..];
        ensure!(suffix.starts_with('{'), "invalid storage counter sample");
        let end = suffix
            .rfind('}')
            .context("unterminated storage counter labels")?;
        let mut labels = BTreeMap::new();
        // These labels are static source-code identifiers, never keys or paths.
        for pair in suffix[1..end].split(',') {
            let (key, value) = pair.split_once('=').context("invalid counter label")?;
            ensure!(
                labels
                    .insert(key, serde_json::from_str::<String>(value)?)
                    .is_none(),
                "duplicate counter label"
            );
        }
        let mut take = |name| {
            labels
                .remove(name)
                .with_context(|| format!("missing {name} label"))
        };
        let key = StorageOperation {
            kind: take("kind")?,
            operation: take("operation")?,
            service: take("service")?,
            api: take("api")?,
            entity: take("entity")?,
        };
        ensure!(labels.is_empty(), "unexpected storage counter labels");
        ensure!(
            matches!(key.kind.as_str(), "indexed" | "keyvalue" | "blob"),
            "unknown storage kind"
        );
        let count = suffix[end + 1..]
            .trim()
            .parse::<u64>()
            .context("storage counter is not an integer")?;
        if counters.insert(key, count).is_some() {
            bail!("duplicate storage counter sample");
        }
    }
    Ok(counters)
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    #[test]
    fn recovery_scrapes_require_evidence_from_the_same_process() {
        let body = r#"golem_executor_build_info{version="test"} 1
golem_replay_metadata_scan_entries_total{start="initial"} 53
golem_compilation_time_seconds_count 7
golem_filesystem_snapshot_restore_seconds_count{outcome="restored"} 13
golem_filesystem_snapshot_restore_seconds_count{outcome="failed"} 0
golem_filesystem_snapshot_restore_seconds_sum{outcome="restored"} 998
"#;
        let after_body = format!(
            "{}golem_replay_metadata_scan_entries_total{{start=\"snapshot\"}} 17\n",
            body.replace("} 13", "} 14")
        );
        let before = RecoverySnapshot {
            endpoint: "a".into(),
            generation: 2,
            counts: parse_recovery_counts(body, true).unwrap(),
        };
        let mut after = RecoverySnapshot {
            endpoint: "a".into(),
            generation: 2,
            counts: parse_recovery_counts(&after_body, true).unwrap(),
        };
        assert_eq!(
            after.delta(&before).unwrap(),
            RecoveryCounts {
                initial_entries: 0,
                snapshot_entries: 17,
                compilations: 0,
                filesystem_restored: 1,
                filesystem_failed: 0,
            }
        );
        assert!(before.delta(&after).is_err());
        after.generation = 3;
        assert!(after.delta(&before).is_err());
        let missing_failed = body.replace(
            "golem_filesystem_snapshot_restore_seconds_count{outcome=\"failed\"} 0\n",
            "",
        );
        assert!(parse_recovery_counts(&missing_failed, true).is_err());
        assert!(parse_recovery_counts(&body.replace("_count", "_ignored"), true).is_err());
        assert!(parse_recovery_counts(&body.replace("_count", "_ignored"), false).is_err());
    }

    fn snapshot(generation: u64, count: u64) -> StorageSnapshot {
        let body = format!(
            "golem_executor_build_info{{version=\"test\"}} 1\n{METRIC}{{kind=\"keyvalue\",operation=\"get_many\",service=\"stream_session_index\",api=\"read_recovery\",entity=\"metadata\"}} {count}\n"
        );
        StorageSnapshot {
            executors: BTreeMap::from([(
                "executor-a".into(),
                ExecutorSnapshot {
                    generation,
                    counters: parse_counters(&body).unwrap(),
                },
            )]),
        }
    }

    #[test]
    fn storage_metrics_deltas_handle_restarts_and_reject_missing_data() {
        assert!(parse_counters("").is_err());
        assert!(parse_counters("<html>proxy error</html>").is_err());
        assert!(
            parse_counters("golem_executor_build_info{version=\"test\"} 1\n")
                .unwrap()
                .is_empty()
        );
        let before = snapshot(0, 100);
        let after = snapshot(0, 107);
        assert_eq!(
            after
                .delta(Some(&before))
                .unwrap()
                .values()
                .copied()
                .collect::<Vec<_>>(),
            vec![7]
        );
        let restarted = snapshot(1, 3);
        assert_eq!(
            restarted
                .delta(Some(&after))
                .unwrap()
                .values()
                .copied()
                .collect::<Vec<_>>(),
            vec![3]
        );
        assert!(snapshot(0, 99).delta(Some(&before)).is_err());
        assert!(StorageSnapshot::default().delta(Some(&before)).is_err());
        let mut missing = after.clone();
        missing
            .executors
            .get_mut("executor-a")
            .unwrap()
            .counters
            .clear();
        assert!(missing.delta(Some(&before)).is_err());
        let mut cluster = after.clone();
        cluster.executors.insert(
            "executor-b".into(),
            snapshot(0, 11).executors.remove("executor-a").unwrap(),
        );
        assert_eq!(
            cluster
                .delta(None)
                .unwrap()
                .values()
                .copied()
                .collect::<Vec<_>>(),
            vec![118]
        );
        let operation = after.delta(None).unwrap().into_keys().next().unwrap();
        assert_eq!(operation.api, "read_recovery");
        let recorder = BenchmarkRecorder::new();
        after
            .record_delta(
                Some(&after),
                &recorder,
                &[(
                    operation,
                    ResultKey::primary("storage-idle-keyvalue-get_many"),
                )],
            )
            .unwrap();
        assert_eq!(recorder.counts().values().next().unwrap(), &vec![0]);
    }
}
