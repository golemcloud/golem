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

use golem_size_analysis::fixtures::{
    CallTarget, CheckedCall, Fixture, FixtureDescriptor, HttpExpected, ToolExpected,
};
use golem_test_framework::benchmark::{
    BenchmarkError, BenchmarkRecorder, BenchmarkResultValue, NonMeasurement, ResultKey,
};
use serde_json::Value;
use std::future::Future;
use std::path::Path;
use std::time::Instant;

/// Deployment-specific clients return canonical JSON and the complete channel evidence.
/// The descriptor consumer owns validation so no failed call can contribute a duration.
pub enum CallOutcome {
    Invoke(Value),
    Http {
        status: u16,
        body: Value,
    },
    Tool {
        result: Value,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
}

fn check(call: &CheckedCall, actual: CallOutcome) -> anyhow::Result<()> {
    match (&call.target, actual) {
        (CallTarget::Invoke { .. }, CallOutcome::Invoke(value)) => {
            anyhow::ensure!(
                value == call.expected,
                "expected {}, got {value}",
                call.expected
            );
        }
        (CallTarget::Http { .. }, CallOutcome::Http { status, body }) => {
            let expected: HttpExpected = serde_json::from_value(call.expected.clone())?;
            anyhow::ensure!(
                status == expected.status,
                "expected HTTP {}, got {status}",
                expected.status
            );
            anyhow::ensure!(
                body == expected.body,
                "expected HTTP body {}, got {body}",
                expected.body
            );
        }
        (
            CallTarget::Tool { .. },
            CallOutcome::Tool {
                result,
                stdout,
                stderr,
            },
        ) => {
            let expected: ToolExpected = serde_json::from_value(call.expected.clone())?;
            anyhow::ensure!(
                result == expected.result,
                "expected tool result {}, got {result}",
                expected.result
            );
            anyhow::ensure!(
                stdout == expected.stdout,
                "tool stdout differs from descriptor"
            );
            anyhow::ensure!(
                stderr == expected.stderr,
                "tool stderr differs from descriptor"
            );
        }
        _ => anyhow::bail!("call outcome does not match the descriptor target kind"),
    }
    Ok(())
}

/// Consumes a generated fixture handoff without generating or deploying an application.
/// The caller supplies a fresh deployed app with the same RunConfig as benchmark-agent cases.
/// Time only the first request, then retain it only if every checked call succeeds.
pub async fn measure_checked_fixture<F, Fut>(
    fixture: Fixture,
    inputs: &Path,
    namespace: &str,
    recorder: &BenchmarkRecorder,
    mut invoke: F,
) -> BenchmarkResultValue
where
    F: FnMut(FixtureDescriptor, CheckedCall) -> Fut,
    Fut: Future<Output = anyhow::Result<CallOutcome>>,
{
    let key = ResultKey::primary(fixture.series());
    let result = async {
        let descriptor = fixture
            .load_descriptor(inputs)
            .map_err(anyhow::Error::msg)?;
        let descriptor = descriptor.bind(namespace).map_err(anyhow::Error::msg)?;
        let mut first_duration = None;
        for (index, call) in descriptor.calls.iter().enumerate() {
            let request_descriptor = descriptor.clone();
            let request_call = call.clone();
            let started = Instant::now();
            let actual = tokio::time::timeout(
                std::time::Duration::from_secs(120),
                invoke(request_descriptor, request_call),
            )
            .await
            .map_err(|error| anyhow::anyhow!("checked call {index} timed out: {error}"))??;
            if index == 0 {
                first_duration = Some(started.elapsed());
            }
            check(call, actual)?;
        }
        Ok::<_, anyhow::Error>(first_duration.expect("bind rejects empty descriptors"))
    }
    .await;
    match result {
        Ok(duration) => {
            recorder.duration(&key, duration);
            Ok(())
        }
        Err(error) => {
            let reason = format!("{}: {error:#}", fixture.series());
            recorder.non_measurement(
                &key,
                NonMeasurement::Invalid {
                    reason: reason.clone(),
                },
            );
            Err(BenchmarkError::new("fixture-validation", reason))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_size_analysis::fixtures::{FixtureKind, Sdk};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use test_r::test;

    #[test]
    async fn checked_fixture_rejects_later_failure_and_missing_descriptor() {
        let inputs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../test-components/size-analysis");
        let fixture = Fixture {
            sdk: Sdk::Scala,
            kind: FixtureKind::RepresentativeAgent,
        };
        let key = ResultKey::primary(fixture.series());
        let calls = AtomicUsize::new(0);
        let recorder = BenchmarkRecorder::new();
        let result = measure_checked_fixture(
            fixture,
            &inputs,
            "checked-run",
            &recorder,
            |descriptor, call| {
                let index = calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    anyhow::ensure!(
                        descriptor.agents["main"].arguments
                            == vec![Value::String("checked-run".into())]
                    );
                    Ok(CallOutcome::Invoke(if index == 0 {
                        call.expected
                    } else {
                        Value::Null
                    }))
                }
            },
        )
        .await;
        assert!(result.is_err());
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "the first successful call must not bypass later checks"
        );
        assert!(recorder.durations().is_empty());
        assert!(matches!(
            recorder.non_measurements()[&key],
            NonMeasurement::Invalid { .. }
        ));
        let recorder = BenchmarkRecorder::new();
        assert!(
            measure_checked_fixture(
                fixture,
                &inputs.join("absent"),
                "run",
                &recorder,
                |_, _| async { panic!("missing descriptor must fail before invocation") }
            )
            .await
            .is_err()
        );
        assert!(recorder.durations().is_empty());
        assert!(matches!(
            recorder.non_measurements()[&key],
            NonMeasurement::Invalid { .. }
        ));
    }

    #[test]
    async fn checked_fixture_checks_all_call_kinds_and_channels() {
        let inputs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../test-components/size-analysis");
        let fixture = Fixture {
            sdk: Sdk::Scala,
            kind: FixtureKind::RepresentativeAgent,
        };
        let recorder = BenchmarkRecorder::new();
        let calls = AtomicUsize::new(0);
        measure_checked_fixture(fixture, &inputs, "success", &recorder, |_, call| {
            calls.fetch_add(1, Ordering::SeqCst);
            async move {
                Ok(match call.target {
                    CallTarget::Invoke { .. } => CallOutcome::Invoke(call.expected),
                    CallTarget::Http { .. } => {
                        let expected: HttpExpected = serde_json::from_value(call.expected)?;
                        CallOutcome::Http {
                            status: expected.status,
                            body: expected.body,
                        }
                    }
                    CallTarget::Tool { .. } => unreachable!(),
                })
            }
        })
        .await
        .unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            fixture.load_descriptor(&inputs).unwrap().calls.len()
        );
        assert_eq!(
            recorder.durations()[&ResultKey::primary(fixture.series())].len(),
            1
        );
        let call = CheckedCall {
            target: CallTarget::Tool {
                component: "provider".into(),
                tool: "tool".into(),
            },
            arguments: serde_json::json!({"argv": [], "stdin": []}),
            expected: serde_json::json!({"result": 7, "stdout": [0, 255], "stderr": [128]}),
        };
        assert!(
            check(
                &call,
                CallOutcome::Tool {
                    result: 7.into(),
                    stdout: vec![0, 255],
                    stderr: vec![128]
                }
            )
            .is_ok()
        );
        assert!(
            check(
                &call,
                CallOutcome::Tool {
                    result: 7.into(),
                    stdout: vec![0, 255],
                    stderr: vec![]
                }
            )
            .is_err()
        );
        assert!(
            check(
                &call,
                CallOutcome::Tool {
                    result: 8.into(),
                    stdout: vec![0, 255],
                    stderr: vec![128]
                }
            )
            .is_err()
        );
        assert!(
            check(
                &call,
                CallOutcome::Tool {
                    result: 7.into(),
                    stdout: vec![0],
                    stderr: vec![128]
                }
            )
            .is_err()
        );
    }
}
