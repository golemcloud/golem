// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use super::*;
use test_r::test;

fn suite_result() -> BenchmarkSuiteResult {
    BenchmarkSuiteResult {
        schema_version: 2,
        harness_version: HARNESS_VERSION,
        sdk_selection: None,
        partitions: vec![],
        suite_fingerprint: None,
        suite: "CI".to_string(),
        environment: "test environment".to_string(),
        version: "0.0.0".to_string(),
        timestamp: jiff::Timestamp::now(),
        runner: None,
        source: None,
        artifacts: None,
        run_id: None,
        run_metadata: None,
        results: vec![],
    }
}

fn selected_ceiling_json() -> serde_json::Value {
    let mut suite = suite_result();
    let environment = measurement_environment();
    suite.add(BenchmarkResult {
        name: "echo".into(),
        entry_version: 1,
        iterations: 3,
        series_key: environment.series_key(HARNESS_VERSION, 1),
        measurement_environment: environment,
        ceiling: None,
        description: "Density ceiling".into(),
        runs: vec![],
        results: vec![],
        run_id: None,
    });
    let mut json = serde_json::to_value(suite).unwrap();
    json["results"][0]["ceiling"] = serde_json::json!({
        "value": 140.0,
        "spread": 0.0,
        "limiting_component": "executor",
        "shape": "small",
        "architecture": "aarch64",
        "shard_manager_mode": "etcd",
        "rpc_route": "direct_between_executors",
        "stores": {"main": "aurora", "indexed": "aurora", "blob": "s3", "cache": "none"},
        "capacity": {
            "aurora_acu_main": 8.0,
            "aurora_acu_indexed": 4.0,
            "cache_bytes": 0.0,
            "executor_disk_read_bytes_per_second": 500_000_000.0,
            "executor_disk_write_bytes_per_second": 250_000_000.0,
            "executor_disk_read_iops": 20_000.0,
            "executor_disk_write_iops": 10_000.0
        },
        "per_agent_memory_bytes": 1073741824,
        "per_agent_disk_bytes": 1073741824,
        "running_bound": 16,
        "pending_bound": 512,
        "workload": "echo",
        "sdk": "rust",
        "service_criterion": "p99 below 250 ms"
    });
    json
}

#[test]
fn selected_ceiling_accepts_complete_measurement() {
    let json = selected_ceiling_json();
    let suite: BenchmarkSuiteResult = serde_json::from_value(json.clone()).unwrap();
    let ceiling = suite.validate_ceiling(0).unwrap();
    assert_eq!(
        serde_json::to_value(ceiling).unwrap(),
        json["results"][0]["ceiling"]
    );
}

fn assert_ceiling_error(json: serde_json::Value, path: &str) {
    let suite: BenchmarkSuiteResult = serde_json::from_value(json).unwrap();
    let error = suite.validate_ceiling(0).unwrap_err().to_string();
    assert!(error.contains(path), "expected {path}, got {error}");
}

#[test]
fn selected_ceiling_names_missing_evidence() {
    let valid = selected_ceiling_json();
    [
        "spread",
        "limiting_component",
        "shape",
        "architecture",
        "shard_manager_mode",
        "rpc_route",
        "stores",
        "capacity",
        "per_agent_memory_bytes",
        "per_agent_disk_bytes",
        "running_bound",
        "pending_bound",
        "workload",
        "sdk",
        "service_criterion",
    ]
    .into_iter()
    .for_each(|field| {
        let mut json = valid.clone();
        json["results"][0]["ceiling"]
            .as_object_mut()
            .unwrap()
            .remove(field)
            .unwrap();
        if matches!(field, "stores" | "capacity") {
            let suite: BenchmarkSuiteResult = serde_json::from_value(json).unwrap();
            assert_eq!(
                suite.validate_ceiling(0).unwrap_err().to_string(),
                format!("missing ceiling.{field}")
            );
        } else {
            assert_ceiling_error(json, &format!("ceiling.{field}"));
        }
    });

    let failures: Vec<_> = [
        ("stores", "cache"),
        ("capacity", "executor_disk_read_bytes_per_second"),
        ("capacity", "executor_disk_write_bytes_per_second"),
        ("capacity", "executor_disk_read_iops"),
        ("capacity", "executor_disk_write_iops"),
    ]
    .into_iter()
    .filter_map(|(map, key)| {
        let mut json = valid.clone();
        json["results"][0]["ceiling"][map]
            .as_object_mut()
            .unwrap()
            .remove(key)
            .unwrap();
        let suite: BenchmarkSuiteResult = serde_json::from_value(json).unwrap();
        let path = format!("ceiling.{map}.{key}");
        match suite.validate_ceiling(0) {
            Err(error) if error.to_string().contains(&path) => None,
            Err(error) => Some(format!("expected {path}, got {error}")),
            Ok(_) => Some(format!("accepted a ceiling without {path}")),
        }
    })
    .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));

    assert_eq!(
        ["stores", "capacity"].map(|map| {
            let mut json = valid.clone();
            json["results"][0]["ceiling"][map] = serde_json::json!({});
            let suite: BenchmarkSuiteResult = serde_json::from_value(json).unwrap();
            suite.validate_ceiling(0).unwrap_err().to_string()
        }),
        [
            "missing ceiling.stores.cache",
            "missing ceiling.capacity.executor_disk_read_bytes_per_second",
        ]
    );

    let mut json = valid.clone();
    json["version"] = " ".into();
    json["results"][0]["ceiling"]["measured_version"] = "1.6.0".into();
    assert_ceiling_error(json, "version");
    ["version", "timestamp"].into_iter().for_each(|field| {
        let mut json = valid.clone();
        json.as_object_mut().unwrap().remove(field).unwrap();
        let error = serde_json::from_value::<BenchmarkSuiteResult>(json).unwrap_err();
        assert!(error.to_string().contains(field), "{error}");
    });
}

#[test]
fn selected_ceiling_distinguishes_measurements_and_lower_bounds() {
    let mut json = selected_ceiling_json();
    json["results"][0]["ceiling"]["lower_bound"] = 180.0.into();
    assert_ceiling_error(json.clone(), "ceiling.value and ceiling.lower_bound");

    json["results"][0]["ceiling"]
        .as_object_mut()
        .unwrap()
        .remove("value")
        .unwrap();
    json["results"][0]["ceiling"]["top_load"] = 200.0.into();
    assert_ceiling_error(json.clone(), "ceiling.limiting_component");
    json["results"][0]["ceiling"]["limiting_component"] = " none ".into();
    assert_ceiling_error(json.clone(), "ceiling.limiting_component");
    json["results"][0]["ceiling"]["limiting_component"] = "none".into();
    let top_load = json["results"][0]["ceiling"]
        .as_object_mut()
        .unwrap()
        .remove("top_load")
        .unwrap();
    assert_ceiling_error(json.clone(), "ceiling.top_load");
    json["results"][0]["ceiling"]["top_load"] = top_load;
    json["results"][0]["ceiling"]["lower_bound"] = (-1.0).into();
    assert_ceiling_error(json.clone(), "ceiling.lower_bound");
    json["results"][0]["ceiling"]["lower_bound"] = 180.0.into();
    json["results"][0]["ceiling"]["per_agent_disk_bytes"] = 10_000_000_000_000_000u64.into();
    let suite: BenchmarkSuiteResult = serde_json::from_value(json.clone()).unwrap();
    let ceiling = suite.validate_ceiling(0).unwrap();
    assert_eq!(ceiling.lower_bound, Some(180.0));
    assert_eq!(ceiling.top_load, Some(200.0));
    assert_eq!(ceiling.limiting_component.as_deref(), Some("none"));
    assert_eq!(ceiling.value, None);
    assert_eq!(
        serde_json::to_value(ceiling).unwrap()["per_agent_disk_bytes"],
        10_000_000_000_000_000u64
    );

    json["results"][0]["ceiling"]
        .as_object_mut()
        .unwrap()
        .remove("lower_bound")
        .unwrap();
    assert_ceiling_error(json.clone(), "ceiling.value and ceiling.lower_bound");
    json["results"][0]["ceiling"]["value"] = 140.0.into();
    assert_ceiling_error(json.clone(), "ceiling.limiting_component");
    json["results"][0]["ceiling"]["limiting_component"] = " none ".into();
    assert_ceiling_error(json.clone(), "ceiling.limiting_component");
    json["results"][0]["ceiling"]["limiting_component"] = "NONE".into();
    assert_ceiling_error(json, "ceiling.limiting_component");
}

#[test]
fn selected_ceiling_rejects_cache_only() {
    let mut json = selected_ceiling_json();
    json["results"][0]["ceiling"]["stores"] = serde_json::json!({"cache": "none"});
    assert_ceiling_error(json, "ceiling.stores must include a state store");
}

#[test]
fn selected_ceiling_requires_blob_store() {
    let mut json = selected_ceiling_json();
    json["results"][0]["ceiling"]["stores"]
        .as_object_mut()
        .unwrap()
        .remove("blob")
        .unwrap();
    assert_ceiling_error(json, "ceiling.stores.blob");
}

#[test]
fn selected_ceiling_rejects_none_as_blob_store() {
    let mut json = selected_ceiling_json();
    json["results"][0]["ceiling"]["stores"]["blob"] = "none".into();
    assert_ceiling_error(json, "ceiling.stores.blob");
}

#[test]
fn selected_ceiling_rejects_none_as_only_state_store() {
    let mut json = selected_ceiling_json();
    json["results"][0]["ceiling"]["stores"] =
        serde_json::json!({"main": "none", "blob": "s3", "cache": "none"});
    assert_ceiling_error(json, "ceiling.stores must include a state store");
}

#[test]
fn selected_ceiling_requires_aurora_capacity_regardless_of_case() {
    let mut json = selected_ceiling_json();
    let ceiling = &mut json["results"][0]["ceiling"];
    ceiling["stores"]["main"] = "Aurora".into();
    ceiling["capacity"]
        .as_object_mut()
        .unwrap()
        .remove("aurora_acu_main")
        .unwrap();
    assert_ceiling_error(json, "ceiling.capacity.aurora_acu_main");
}

#[test]
fn selected_ceiling_rejects_unknown_shape() {
    let mut json = selected_ceiling_json();
    json["results"][0]["ceiling"]["shape"] = "smal".into();
    assert_ceiling_error(json, "ceiling.shape");
}

#[test]
fn selected_ceiling_rejects_zero_memory() {
    let mut json = selected_ceiling_json();
    json["results"][0]["ceiling"]["per_agent_memory_bytes"] = 0.into();
    assert_ceiling_error(json, "ceiling.per_agent_memory_bytes");
}

#[test]
fn selected_ceiling_rejects_invalid_evidence() {
    let valid = selected_ceiling_json();
    [
        ("per_agent_disk_bytes", serde_json::Value::Null),
        ("per_agent_disk_bytes", 0.into()),
        ("running_bound", 0.into()),
        ("shape", " ".into()),
        ("value", (-1.0).into()),
        ("top_load", (-1.0).into()),
        ("spread", (-1.0).into()),
        ("stores", serde_json::json!({"main": " "})),
        ("capacity.nvme_iops", (-1.0).into()),
        ("capacity.aurora_acu_indexed", serde_json::Value::Null),
        ("capacity.aurora_acu_indexed", 0.0.into()),
    ]
    .into_iter()
    .for_each(|(field, value)| {
        let mut json = valid.clone();
        let ceiling = &mut json["results"][0]["ceiling"];
        if let Some((map, key)) = field.split_once('.') {
            if value.is_null() {
                ceiling[map].as_object_mut().unwrap().remove(key).unwrap();
            } else {
                ceiling[map][key] = value;
            }
        } else {
            ceiling[field] = value;
        }
        assert_ceiling_error(json, &format!("ceiling.{field}"));
    });

    let mut suite: BenchmarkSuiteResult = serde_json::from_value(valid).unwrap();
    suite.results[0].ceiling.as_mut().unwrap().spread = Some(f64::NAN);
    assert!(
        suite
            .validate_ceiling(0)
            .unwrap_err()
            .to_string()
            .contains("ceiling.spread")
    );
    let ceiling = suite.results[0].ceiling.as_mut().unwrap();
    ceiling.spread = Some(0.0);
    ceiling.per_agent_disk_bytes = Some(10_000_000_000_000_001);
    assert_eq!(
        suite.validate_ceiling(0).unwrap().per_agent_disk_bytes,
        Some(10_000_000_000_000_001)
    );
}

#[test]
fn selected_ceiling_route_does_not_change_series_identity() {
    let mut json = selected_ceiling_json();
    let direct: BenchmarkSuiteResult = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(
        direct.validate_ceiling(0).unwrap().rpc_route,
        Some(RpcRoute::DirectBetweenExecutors)
    );
    json["results"][0]["ceiling"]["rpc_route"] = "through_worker_service".into();
    let mut through: BenchmarkSuiteResult = serde_json::from_value(json.clone()).unwrap();
    through.results.insert(0, direct.results[0].clone());
    let ceiling = through.validate_ceiling(1).unwrap();
    assert_eq!(ceiling.rpc_route, Some(RpcRoute::ThroughWorkerService));
    assert_eq!(
        serde_json::to_value(ceiling).unwrap(),
        json["results"][0]["ceiling"]
    );
    assert_eq!(through.results[0].series_key, through.results[1].series_key);
    json["results"][0]["ceiling"]["rpc_route"] = "direct".into();
    assert!(serde_json::from_value::<BenchmarkSuiteResult>(json.clone()).is_err());
    json["results"][0]["ceiling"]["rpc_route"] = " direct_between_executors ".into();
    assert!(serde_json::from_value::<BenchmarkSuiteResult>(json.clone()).is_err());

    json["results"][0]["ceiling"]["rpc_route"] = serde_json::Value::Null;
    assert_ceiling_error(json.clone(), "ceiling.rpc_route");

    json["results"][0]["ceiling"]["rpc_route"] =
        serde_json::json!({"direct_between_executors": null});
    let text_rejects_object =
        serde_json::from_str::<BenchmarkSuiteResult>(&json.to_string()).is_err();
    let value_rejects_object = serde_json::from_value::<BenchmarkSuiteResult>(json).is_err();
    assert_eq!((text_rejects_object, value_rejects_object), (true, true));
}

#[test]
fn ceiling_iteration_merge_rejects_mixed_rpc_routes() {
    let mut first: BenchmarkSuiteResult = serde_json::from_value(selected_ceiling_json()).unwrap();
    first.run_id = Some("first".into());
    let recorder = BenchmarkRecorder::new();
    recorder.duration(&ResultKey::primary("latency"), Duration::from_millis(10));
    let mut run = BenchmarkRunResult::new(run_config());
    run.add_iteration(0, recorder);
    first.results[0].iterations = 1;
    first.results[0].results = vec![run];

    let mut second = first.clone();
    second.run_id = Some("second".into());
    let merged =
        BenchmarkSuiteResult::merge_iterations(vec![first.clone(), second.clone()]).unwrap();
    assert_eq!(merged.results[0].iterations, 2);

    second.results[0].ceiling.as_mut().unwrap().rpc_route = Some(RpcRoute::ThroughWorkerService);
    let error = BenchmarkSuiteResult::merge_iterations(vec![first, second]).unwrap_err();
    assert_eq!(error.to_string(), "iteration entry mismatch");
}

#[test]
fn ordinary_result_only_fails_when_selected_as_a_ceiling() {
    let mut json = selected_ceiling_json();
    let ceiling = json["results"][0]
        .as_object_mut()
        .unwrap()
        .remove("ceiling")
        .unwrap();
    let mut suite: BenchmarkSuiteResult = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(serde_json::to_value(&suite).unwrap(), json);
    assert_ceiling_error(json, "ceiling");
    assert!(
        suite
            .validate_ceiling(1)
            .unwrap_err()
            .to_string()
            .contains("results[1]")
    );
    let mut selected = suite.results[0].clone();
    selected.ceiling = Some(serde_json::from_value(ceiling).unwrap());
    suite.add(selected);
    assert_eq!(
        suite.validate_ceiling(0).unwrap_err().to_string(),
        "missing ceiling"
    );
    assert!(suite.validate_ceiling(1).is_ok());
}

#[test]
fn schema_two_requires_explicit_versions() {
    assert!(
        serde_json::from_value::<BenchmarkSuiteResult>(serde_json::json!({
            "suite": "CI",
            "environment": "test environment",
            "version": "0.0.0",
            "timestamp": "2026-08-19T00:00:00Z",
            "results": []
        }))
        .is_err()
    );
    let mut json = serde_json::to_value(suite_result()).unwrap();
    json["schema_version"] = serde_json::json!(1);
    assert!(serde_json::from_value::<BenchmarkSuiteResult>(json).is_err());
}

#[test]
fn appending_preserves_runner_and_source_metadata() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("results.json");
    let mut existing = suite_result();
    existing.runner = Some(BenchmarkRunner {
        id: "amp-orb-a1.xxlarge".to_string(),
        label: Some("Amp orb (a1.xxlarge)".to_string()),
    });
    existing.source = Some(BenchmarkSource {
        repository: Some("golemcloud/golem".to_string()),
        commit_sha: Some("0123456789abcdef".to_string()),
        source_ref: Some("refs/heads/main".to_string()),
    });
    existing.save_to_json(&path).unwrap();

    suite_result().add_to_json(&path).unwrap();

    let raw = std::fs::read_to_string(path).unwrap();
    let collection: BenchmarkSuiteResultCollection = serde_json::from_str(&raw).unwrap();
    assert_eq!(collection.runs.len(), 2);
    assert_eq!(collection.runs[0], existing);
    assert_eq!(collection.runs[1].runner, None);
    assert_eq!(collection.runs[1].source, None);
    assert!(raw.contains("\"commitSha\""));
    assert!(raw.contains("\"ref\""));
    assert!(!raw.contains("\"commit_sha\""));
    assert!(!raw.contains("\"source_ref\""));
}

fn run_config() -> RunConfig {
    RunConfig {
        cluster_size: 1,
        size: 10,
        length: 100,
        disable_compilation_cache: false,
    }
}

#[test]
fn benchmark_artifact_provenance_round_trips() {
    let directory = tempfile::tempdir().unwrap();
    let runner = directory.path().join("runner");
    let fixture = directory.path().join("fixture.wasm");
    std::fs::write(&runner, b"abc").unwrap();
    std::fs::write(&fixture, b"").unwrap();
    let artifacts = BenchmarkArtifacts::collect(
        &runner,
        &BTreeMap::from([("worker-executor".into(), runner.clone())]),
        &BTreeMap::from([("fixture".into(), fixture.clone())]),
    )
    .unwrap();
    assert_eq!(
        artifacts.runner.sha256,
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        artifacts.fixtures["fixture"].sha256,
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    let mut suite = suite_result();
    suite.artifacts = Some(artifacts);
    let json = serde_json::to_string(&suite).unwrap();
    assert_eq!(
        serde_json::from_str::<BenchmarkSuiteResult>(&json).unwrap(),
        suite
    );
    assert!(BenchmarkArtifact::from_path(&directory.path().join("absent")).is_err());
}

#[test]
fn benchmark_retains_primary_counts_raw_samples_and_selected_zeros() {
    let mut result = BenchmarkRunResult::new(run_config());
    let recorder = BenchmarkRecorder::new();
    recorder.count(&ResultKey::primary("seeded-sessions"), 0);
    recorder.count(&ResultKey::primary("items"), 7);
    recorder.count(&ResultKey::secondary("diagnostic-zero"), 0);
    recorder.duration(&ResultKey::primary("first-item"), Duration::from_millis(3));
    recorder.duration(&ResultKey::primary("first-item"), Duration::from_millis(17));
    result.add_iteration(0, recorder);
    let mut compact = result.clone();
    compact.drop_zero_counts(false);
    assert!(
        !compact
            .count_results
            .contains_key(&ResultKey::primary("seeded-sessions"))
    );
    result.drop_zero_counts(true);
    result.keep_primary_only();
    let json = serde_json::to_string(&result).unwrap();
    let parsed: BenchmarkRunResult = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.count_results.len(), 2);
    assert_eq!(
        parsed.iteration_results[0].count_samples[&ResultKey::primary("seeded-sessions")],
        vec![0]
    );
    assert_eq!(
        parsed.iteration_results[0].count_samples[&ResultKey::primary("items")],
        vec![7]
    );
    assert_eq!(
        parsed.iteration_results[0].duration_samples[&ResultKey::primary("first-item")],
        vec![3.0, 17.0]
    );
    let wire: serde_json::Value = serde_json::from_str(&json).unwrap();
    for field in ["duration_results", "count_results"] {
        for aggregate in wire[field].as_object().unwrap().values() {
            assert!(aggregate.get("all").is_none());
            assert!(aggregate.get("perIteration").is_none());
        }
    }
    assert_eq!(
        parsed.duration_results[&ResultKey::primary("first-item")].avg,
        Duration::from_millis(10)
    );
}

fn recorder_with_failures(messages: &[&str]) -> BenchmarkRecorder {
    let recorder = BenchmarkRecorder::new();
    recorder.duration(&"invocation".into(), Duration::from_millis(5));
    for message in messages {
        recorder.failure(&"invocation".into(), *message);
    }
    recorder
}

#[test]
fn failures_aggregate_across_iterations_with_capped_distinct_samples() {
    let mut result = BenchmarkRunResult::new(run_config());
    result.add(recorder_with_failures(&[
        "status 503",
        "status 503",
        "timed out",
    ]));
    result.add(recorder_with_failures(&[
        "status 502",
        "status 500",
        "status 504",
        "status 429",
        "status 408",
    ]));

    let failure = &result.failures[&ResultKey::primary("invocation")];
    assert_eq!(failure.count, 8);
    assert_eq!(failure.per_iteration.iter().map(Vec::len).sum::<usize>(), 8);
    assert_eq!(failure.per_iteration[1][4], "status 408");
    assert_eq!(failure.samples.len(), MAX_FAILURE_SAMPLES);
    assert_eq!(
        failure.samples,
        vec![
            "status 503",
            "timed out",
            "status 502",
            "status 500",
            "status 504"
        ]
    );
    assert_eq!(result.failure_count(), 8);
}

#[test]
fn run_result_without_failures_round_trips() {
    let mut result = BenchmarkRunResult::new(run_config());
    let recorder = BenchmarkRecorder::new();
    recorder.duration(&"invocation".into(), Duration::from_millis(5));
    result.add(recorder);

    let json = serde_json::to_string(&result).unwrap();
    assert!(!json.contains("failures"));

    let parsed: BenchmarkRunResult = serde_json::from_value(serde_json::json!({
        "iteration_results": [],
        "run_config": {
            "clusterSize": 1, "size": 10, "length": 100, "disableCompilationCache": false
        },
        "duration_results": {
            "invocation": {
                "avg": 5.0, "min": 5.0, "max": 5.0, "median": 5.0,
                "p90": 5.0, "p95": 5.0, "p99": 5.0
            }
        }
    }))
    .unwrap();
    assert!(parsed.failures.is_empty());
    assert_eq!(parsed.failure_count(), 0);
}

#[test]
fn benchmark_failures_survive_primary_only_filter() {
    let mut result = BenchmarkRunResult::new(run_config());
    let recorder = recorder_with_failures(&["status 503 for http://x: overloaded"]);
    recorder.failure(&ResultKey::secondary("worker-1"), "status 503");
    result.add(recorder);
    result.keep_primary_only();
    result.drop_details();

    assert_eq!(result.failures.len(), 2);
    let json = serde_json::to_string(&result).unwrap();
    let parsed: BenchmarkRunResult = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.failures, result.failures);
    assert_eq!(
        parsed.failures[&ResultKey::primary("invocation")].samples,
        vec!["status 503 for http://x: overloaded"]
    );
}

#[test]
fn unavailable_series_retain_reasons_and_never_contribute_samples() {
    use super::super::NonMeasurement;
    let key = ResultKey::primary("invocation");
    let recorder = BenchmarkRecorder::new();
    recorder.duration(&key, Duration::from_millis(7));
    recorder.non_measurement(
        &key,
        NonMeasurement::Invalid {
            reason: "wrong CPU result".into(),
        },
    );
    let invalid_reason = InvalidReason::Authentication {
        route: "/anonymous".into(),
        status: 403,
    };
    recorder.invalidate(invalid_reason.clone());
    let mut result = BenchmarkRunResult::new(run_config());
    result.add_iteration(0, recorder);
    let recorder = BenchmarkRecorder::new();
    recorder.non_measurement(
        &key,
        NonMeasurement::NotApplicable {
            reason: "no HTTP mount".into(),
        },
    );
    result.add_iteration(1, recorder);
    result.keep_primary_only();
    result.drop_zero_counts(false);
    result.drop_details();
    let mut parsed: BenchmarkRunResult =
        serde_json::from_str(&serde_json::to_string(&result).unwrap()).unwrap();
    assert!(parsed.duration_results.is_empty());
    assert!(parsed.count_results.is_empty());
    assert_eq!(parsed.failure_count(), 1);
    assert_eq!(parsed.invalid_reasons, vec![invalid_reason.clone()]);
    assert_eq!(
        parsed.iteration_results[0].invalid_reasons,
        vec![invalid_reason]
    );
    assert!(parsed.iteration_results[1].invalid_reasons.is_empty());
    assert_eq!(
        parsed.iteration_results[0].non_measurements[&key].reason(),
        "wrong CPU result"
    );
    assert_eq!(
        parsed.iteration_results[1].non_measurements[&key].reason(),
        "no HTTP mount"
    );
    for iteration in &parsed.iteration_results {
        iteration.validate().unwrap();
    }
    parsed.iteration_results[1]
        .duration_samples
        .insert(key.clone(), vec![0.0]);
    assert!(parsed.iteration_results[1].validate().is_err());
    parsed.iteration_results[1].duration_samples.clear();
    parsed.iteration_results[1]
        .non_measurements
        .insert(key, NonMeasurement::NotApplicable { reason: " ".into() });
    assert!(parsed.iteration_results[1].validate().is_err());
}

#[test]
fn suite_report_is_loud_about_failures_and_silent_without_them() {
    let mut clean = BenchmarkRunResult::new(run_config());
    clean.add(recorder_with_failures(&[]));
    let mut failing = BenchmarkRunResult::new(run_config());
    failing.add(recorder_with_failures(&[
        "status 503 for http://x: overloaded",
    ]));

    let mut suite = suite_result();
    suite.add(BenchmarkResult {
        name: "clean".to_string(),
        entry_version: 1,
        iterations: 1,
        series_key: measurement_environment().series_key(HARNESS_VERSION, 1),
        measurement_environment: measurement_environment(),
        ceiling: None,
        description: "no failures".to_string(),
        runs: vec![run_config()],
        results: vec![clean],
        run_id: None,
    });
    assert_eq!(suite.failure_count(), 0);
    let report = suite.view().to_string();
    assert!(!report.contains("FAILURES"), "{report}");

    suite.add(BenchmarkResult {
        name: "failing".to_string(),
        entry_version: 1,
        iterations: 1,
        series_key: measurement_environment().series_key(HARNESS_VERSION, 1),
        measurement_environment: measurement_environment(),
        ceiling: None,
        description: "one retried invocation".to_string(),
        runs: vec![run_config()],
        results: vec![failing],
        run_id: None,
    });
    assert_eq!(suite.failure_count(), 1);
    let report = suite.view().to_string();
    assert!(
        report.contains("FAILURES: 1 failed attempts in 1 of 2 benchmarks"),
        "{report}"
    );
    assert!(report.contains("failing: 1 failed attempts"), "{report}");
    assert!(
        report.contains("1 failed attempts for 'invocation'"),
        "{report}"
    );
    assert!(
        report.contains("status 503 for http://x: overloaded"),
        "{report}"
    );
    assert_eq!(report.matches("FAILURES:").count(), 3, "{report}");
}

#[test]
fn schema_two_requires_harness_version() {
    let mut result = serde_json::to_value(suite_result()).unwrap();
    result.as_object_mut().unwrap().remove("harness_version");
    assert!(serde_json::from_value::<BenchmarkSuiteResult>(result).is_err());
}

#[test]
fn console_scopes_invalid_runs_and_keeps_only_valid_performance_rows() {
    let runs: Vec<_> = [7, 13, 19]
        .into_iter()
        .map(|size| RunConfig {
            size,
            ..run_config()
        })
        .collect();
    let results = runs
        .iter()
        .map(|config| {
            let recorder = BenchmarkRecorder::new();
            recorder.duration(
                &"invocation".into(),
                Duration::from_millis(config.size as u64),
            );
            recorder.count(&"items".into(), config.size as u64);
            if config.size != 7 {
                recorder.invalidate(InvalidReason::Authentication {
                    route: "/anonymous".into(),
                    status: 403,
                });
            }
            let mut run = BenchmarkRunResult::new(config.clone());
            run.add_iteration(0, recorder);
            run
        })
        .collect();
    let mut result = BenchmarkResult {
        name: "latency".into(),
        description: String::new(),
        entry_version: 1,
        iterations: 1,
        series_key: "key".into(),
        measurement_environment: measurement_environment(),
        ceiling: None,
        runs,
        results,
        run_id: None,
    };
    let shown = result.view().to_string();
    let invalid: Vec<_> = shown
        .lines()
        .filter(|line| line.contains("INVALID"))
        .collect();
    assert_eq!(invalid.len(), 2);
    for size in [13, 19] {
        assert!(
            invalid
                .iter()
                .any(|line| line.contains(&format!("size {size}"))
                    && line.contains("/anonymous")
                    && line.contains("403")),
            "{shown}"
        );
    }
    let (_, tables) = shown.split_once("Results for").unwrap();
    assert!(tables.contains("7.00ms"), "{shown}");
    assert!(!tables.contains("13"), "{shown}");
    assert!(!tables.contains("19"), "{shown}");
    let saved: BenchmarkResult =
        serde_json::from_str(&serde_json::to_string(&result).unwrap()).unwrap();
    assert_eq!(
        serde_json::to_value(&saved).unwrap(),
        serde_json::to_value(&result).unwrap()
    );
    for run in &saved.results {
        assert_eq!(
            run.iteration_results[0].duration_samples[&ResultKey::primary("invocation")],
            vec![run.run_config.size as f64]
        );
    }
    result.results.remove(0);
    let shown = result.view().to_string();
    assert_eq!(
        shown
            .lines()
            .filter(|line| line.contains("INVALID"))
            .count(),
        2
    );
    assert!(!shown.contains("Results for"), "{shown}");
}

fn measurement_environment() -> MeasurementEnvironment {
    MeasurementEnvironment {
        runner_id: "runner-a".into(),
        hardware_fingerprint: "cpu-a".into(),
        storage_profile: "postgres".into(),
        sockets_enabled: false,
    }
}

#[test]
fn remote_identity_requires_complete_explicit_provenance() {
    let environment = measurement_environment();
    let value = serde_json::to_value(&environment).unwrap();
    assert_eq!(
        MeasurementEnvironment::parse_remote(&value.to_string()).unwrap(),
        environment
    );
    for field in [
        "runner_id",
        "hardware_fingerprint",
        "storage_profile",
        "sockets_enabled",
    ] {
        let mut missing = value.clone();
        missing.as_object_mut().unwrap().remove(field);
        assert!(MeasurementEnvironment::parse_remote(&missing.to_string()).is_err());
        if field != "sockets_enabled" {
            missing[field] = serde_json::json!(" ");
            assert!(MeasurementEnvironment::parse_remote(&missing.to_string()).is_err());
        }
    }
}

#[test]
fn suite_add_does_not_rewrite_entry_identity() {
    let mut suite = suite_result();
    suite.runner = Some(BenchmarkRunner {
        id: "different-runner".into(),
        label: None,
    });
    let environment = measurement_environment();
    let entry = BenchmarkResult {
        name: "case".into(),
        description: "test".into(),
        entry_version: 3,
        iterations: 1,
        series_key: environment.series_key(HARNESS_VERSION, 3),
        measurement_environment: environment,
        ceiling: None,
        runs: vec![],
        results: vec![],
        run_id: None,
    };
    suite.add(entry.clone());
    assert_eq!(suite.results[0], entry);
}

#[test]
fn hardware_memory_classes_preserve_series_across_runner_memory_variation() {
    const GIB: u64 = 1024 * 1024 * 1024;
    let cpus = vec![("vendor".into(), "brand".into())];
    let fingerprint = |bytes| MeasurementEnvironment::hardware_fingerprint("x86_64", &cpus, bytes);
    // SHA-256 of ["x86_64",[["vendor","brand"]],128].
    let expected = "75e61b6ec5f5986297118d93cf3b4ad6336b4c523098febbedbeff4e9690c8cc";
    let mut environment = measurement_environment();
    let expected_series = "a920263ef28b2269396cdb6155ef9931967d987e22515f75438d849b64c6bae3";
    for bytes in (113..=124)
        .map(|gib| gib * GIB)
        .chain([65 * GIB, 128 * GIB, 129 * GIB - 1])
    {
        environment.hardware_fingerprint = fingerprint(bytes);
        assert_eq!(environment.hardware_fingerprint, expected, "{bytes}");
        assert_eq!(environment.series_key(1, 3), expected_series, "{bytes}");
    }
    for bytes in [64 * GIB, 129 * GIB] {
        environment.hardware_fingerprint = fingerprint(bytes);
        assert_ne!(environment.hardware_fingerprint, expected, "{bytes}");
        assert_ne!(environment.series_key(1, 3), expected_series, "{bytes}");
    }
    assert_eq!(fingerprint(31 * GIB), fingerprint(32 * GIB));
    assert_ne!(
        fingerprint(128 * GIB),
        MeasurementEnvironment::hardware_fingerprint(
            "x86_64",
            &[("other-vendor".into(), "brand".into())],
            128 * GIB,
        )
    );
}

#[test]
fn sockets_identity_honors_inherited_setting_and_benchmark_override() {
    assert!(!resolve_sockets_enabled(None, None));
    assert!(resolve_sockets_enabled(None, Some("true")));
    assert!(!resolve_sockets_enabled(None, Some("false")));
    assert!(resolve_sockets_enabled(Some("true"), None));
    assert!(!resolve_sockets_enabled(Some("false"), None));
    assert!(!resolve_sockets_enabled(Some("false"), Some("true")));
    assert!(resolve_sockets_enabled(Some("true"), Some("false")));
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        jail.set_env("GOLEM__OUTBOUND_SOCKETS__ENABLED", "true");
        assert!(benchmark_sockets_enabled());
        jail.set_env("GOLEM_BENCH_SOCKETS_ENABLED", "false");
        assert!(!benchmark_sockets_enabled());
        Ok(())
    });
}

#[test]
fn series_identity_uses_only_the_six_contract_inputs() {
    let environment = measurement_environment();
    assert_eq!(
        environment.series_key(HARNESS_VERSION, 3),
        "9bf68d593be4fe0ef70c350aead67806c9ff4aa414212de513feae815c8a8d9e"
    );
    let key = environment.series_key(1, 3);
    assert_eq!(key, environment.series_key(1, 3));
    assert_ne!(key, environment.series_key(2, 3));
    assert_ne!(key, environment.series_key(1, 4));
    for field in 0..4 {
        let mut changed = environment.clone();
        match field {
            0 => changed.runner_id = "runner-b".into(),
            1 => changed.hardware_fingerprint = "cpu-b".into(),
            2 => changed.storage_profile = "redis".into(),
            _ => changed.sockets_enabled = true,
        }
        assert_ne!(key, changed.series_key(1, 3));
    }
    let cpus = vec![("vendor".into(), "brand".into())];
    let x86 = MeasurementEnvironment::hardware_fingerprint("x86_64", &cpus, 1024);
    assert_eq!(
        x86,
        MeasurementEnvironment::hardware_fingerprint("x86_64", &cpus, 1024)
    );
    assert_ne!(
        x86,
        MeasurementEnvironment::hardware_fingerprint("aarch64", &cpus, 1024)
    );

    let mut suite = suite_result();
    let entry = BenchmarkResult {
        name: "case-path-a".into(),
        entry_version: 3,
        iterations: 3,
        series_key: environment.series_key(HARNESS_VERSION, 3),
        measurement_environment: environment,
        ceiling: None,
        description: "test case".into(),
        runs: vec![run_config()],
        results: vec![],
        run_id: None,
    };
    suite.add(entry.clone());
    let mut other = entry;
    other.name = "case-path-b".into();
    other.runs[0].size = 29;
    other.ceiling = Some(CeilingMeasurement {
        running_bound: Some(7),
        pending_bound: Some(13),
        pause_millis: Some(31),
        ..Default::default()
    });
    suite.source = Some(BenchmarkSource {
        repository: None,
        commit_sha: Some("different-commit".into()),
        source_ref: None,
    });
    suite.artifacts = Some(BenchmarkArtifacts {
        runner: BenchmarkArtifact {
            path: "runner".into(),
            sha256: "changed-runner".into(),
        },
        services: BTreeMap::new(),
        fixtures: BTreeMap::from([(
            "fixture".into(),
            BenchmarkArtifact {
                path: "fixture.wasm".into(),
                sha256: "changed-fixture".into(),
            },
        )]),
    });
    suite.add(other);
    let parsed: BenchmarkSuiteResult =
        serde_json::from_str(&serde_json::to_string(&suite).unwrap()).unwrap();
    assert_ne!(parsed.results[0].name, parsed.results[1].name);
    assert_ne!(parsed.results[0].runs, parsed.results[1].runs);
    assert_eq!(parsed.results[0].series_key, parsed.results[1].series_key);
}

#[test]
fn partials_merge_once_with_complete_identity_and_evidence() {
    use crate::config::BenchmarkCliParameters;
    use clap::Parser;
    let params = BenchmarkCliParameters::parse_from(["benchmarks", "benchmark", "noop", "spawned"]);
    let mode = params.benchmark_config.mode();
    let suite: BenchmarkSuite = serde_yaml::from_str("name: CI\nbenchmarks:\n  - name: startup\n    version: 2\n    partition: startup\n    iterations: 3\n    clusterSize: [1]\n    size: [7, 11]\n    length: [13]\n    disableCompilationCache: true\n  - name: streaming-rpc\n    version: 4\n    partition: bulk\n    iterations: 3\n    clusterSize: [5]\n    size: [17]\n    length: [19]\n").unwrap();
    let mut template = suite_result();
    template.run_id = Some("workflow-17-attempt-2".into());
    template.suite_fingerprint = Some(suite.fingerprint());
    template.sdk_selection = Some(super::super::languages::SdkSelection::new(
        jiff::civil::date(2026, 12, 1),
        true,
    ));
    template.source = Some(BenchmarkSource {
        repository: Some("golemcloud/golem".into()),
        commit_sha: Some("a".repeat(40)),
        source_ref: Some("refs/heads/main".into()),
    });
    template.artifacts = Some(BenchmarkArtifacts {
        runner: BenchmarkArtifact {
            path: "benchmarks".into(),
            sha256: "runner-hash".into(),
        },
        services: BenchmarkArtifacts::SERVICE_EXECUTABLES
            .into_iter()
            .map(|(name, path)| {
                (
                    name.into(),
                    BenchmarkArtifact {
                        path: path.into(),
                        sha256: format!("hash-{name}"),
                    },
                )
            })
            .collect(),
        fixtures: BTreeMap::new(),
    });
    let partials: Vec<_> = suite
        .benchmarks
        .iter()
        .enumerate()
        .map(|(job, item)| {
            let mut partial = template.clone();
            partial.partitions = vec![item.partition.unwrap()];
            for name in suite
                .select_partition(item.partition.unwrap())
                .unwrap()
                .fixture_names()
            {
                partial.artifacts.as_mut().unwrap().fixtures.insert(
                    name.into(),
                    BenchmarkArtifact {
                        path: format!("{name}.wasm"),
                        sha256: format!("hash-{name}"),
                    },
                );
            }
            let mut environment = measurement_environment();
            environment.hardware_fingerprint = format!("machine-{job}");
            let runs = item.runs(mode);
            let results = runs
                .iter()
                .map(|config| {
                    let mut result = BenchmarkRunResult::new(config.clone());
                    for (index, duration) in [11, 0, 37].into_iter().enumerate() {
                        let recorder = BenchmarkRecorder::new();
                        if index == 1 {
                            recorder.failure(&"invocation".into(), "failed middle iteration");
                            if config.size == 7 {
                                recorder.invalidate(InvalidReason::Authentication {
                                    route: "/anonymous".into(),
                                    status: 401,
                                });
                            }
                        } else {
                            recorder.duration(
                                &"invocation".into(),
                                Duration::from_millis(duration + config.size as u64),
                            );
                        }
                        result.add_iteration(index, recorder);
                    }
                    result
                })
                .collect();
            partial.add(BenchmarkResult {
                name: if item.disable_compilation_cache.unwrap_or_default() {
                    format!("{}-no-cache", item.name)
                } else {
                    item.name.clone()
                },
                entry_version: item.version,
                iterations: item.iterations,
                series_key: environment.series_key(HARNESS_VERSION, item.version),
                measurement_environment: environment,
                ceiling: None,
                description: "test".into(),
                runs,
                results,
                run_id: None,
            });
            partial.artifacts.as_mut().unwrap().fixtures.insert(
                format!("fixture-{job}"),
                BenchmarkArtifact {
                    path: format!("fixture-{job}.wasm"),
                    sha256: format!("hash-{job}"),
                },
            );
            partial
        })
        .collect();
    let merged = BenchmarkSuiteResult::merge_partials(&suite, mode, partials.clone()).unwrap();
    assert_eq!(
        merged.results,
        partials
            .iter()
            .flat_map(|p| p.results.clone())
            .collect::<Vec<_>>()
    );
    assert_eq!(merged.artifacts.as_ref().unwrap().fixtures.len(), 4);
    assert_eq!(merged.failure_count(), 3);
    assert_eq!(merged.invalid_count(), 1);
    assert_eq!(
        merged.results[0].results[0].iteration_results[1]
            .invalid_reasons
            .len(),
        1
    );
    assert!(merged.results[0].results[1].invalid_reasons.is_empty());
    assert_ne!(
        merged.results[0]
            .measurement_environment
            .hardware_fingerprint,
        merged.results[1]
            .measurement_environment
            .hardware_fingerprint
    );
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("merged.json");
    merged.save_to_json(&output).unwrap();
    let saved: BenchmarkSuiteResultCollection =
        serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap();
    assert_eq!(
        serde_json::to_value(saved.runs).unwrap(),
        serde_json::to_value(vec![merged]).unwrap()
    );

    let mut duplicate_suite = suite.clone();
    let mut duplicate = suite.benchmarks[0].clone();
    duplicate.size = vec![29];
    duplicate_suite.benchmarks.push(duplicate);
    assert!(
        BenchmarkSuiteResult::merge_partials(&duplicate_suite, mode, partials.clone()).is_err()
    );
    duplicate_suite.benchmarks.pop();
    duplicate_suite.benchmarks[1].name = "startup-no-cache".into();
    assert!(duplicate_suite.validate_entry_names().is_err());

    for mutation in 0..21 {
        let mut wrong = partials.clone();
        match mutation {
            0 => wrong[1].source.as_mut().unwrap().commit_sha = Some("commit-b".into()),
            1 => wrong[1].harness_version += 1,
            2 => wrong[1].run_id = Some("other-attempt".into()),
            3 => wrong[1].timestamp += jiff::SignedDuration::from_secs(1),
            4 => wrong[1].suite_fingerprint = Some("other-suite".into()),
            5 => wrong[1].runner.as_mut().unwrap().id = "other-runner".into(),
            6 => wrong[1].partitions = wrong[0].partitions.clone(),
            7 => {
                let duplicate = wrong[0].results[0].clone();
                wrong[0].results.push(duplicate);
            }
            8 => wrong[1].results[0].entry_version += 1,
            9 => wrong[1].results[0].results[0]
                .iteration_results
                .pop()
                .map(|_| ())
                .unwrap(),
            10 => {
                wrong.pop();
            }
            11 => wrong[1].artifacts.as_mut().unwrap().runner.sha256 = "different-binary".into(),
            12 => {
                let mut fixture =
                    wrong[0].artifacts.as_ref().unwrap().fixtures["fixture-0"].clone();
                fixture.sha256 = "conflict".into();
                wrong[1]
                    .artifacts
                    .as_mut()
                    .unwrap()
                    .fixtures
                    .insert("fixture-0".into(), fixture);
            }
            13 => {
                for partial in &mut wrong {
                    partial.artifacts.as_mut().unwrap().services.clear();
                }
            }
            14 => {
                wrong[1]
                    .artifacts
                    .as_mut()
                    .unwrap()
                    .fixtures
                    .remove("golem_it_agent_rpc_rust_release");
            }
            15 => wrong[1].artifacts = None,
            16 => {
                for partial in &mut wrong {
                    partial.source.as_mut().unwrap().commit_sha = Some("short".into());
                }
            }
            17 => {
                for partial in &mut wrong {
                    partial.source.as_mut().unwrap().source_ref = None;
                }
            }
            18 => wrong[1].sdk_selection = None,
            19 => {
                for partial in &mut wrong {
                    partial.sdk_selection.as_mut().unwrap().selected.pop();
                }
            }
            _ => {
                wrong[0].results[0].results.pop();
                wrong[0].results[0].runs.pop();
            }
        }
        assert!(
            BenchmarkSuiteResult::merge_partials(&suite, mode, wrong).is_err(),
            "mutation {mutation} was accepted"
        );
    }
}
