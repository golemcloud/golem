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

//! Runs the Autobahn test suite as a client of a `webSocket` route that echoes every message.

use crate::Tracing;
use crate::app::{TestContext, cmd, flag};
use golem_cli::{fs, versions};
use indoc::{formatdoc, indoc};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::ExitStatus;
use std::time::{Duration, Instant};
use test_r::{inherit_test_dep, test, timeout};
use tokio::process::Command;

inherit_test_dep!(Tracing);

const AUTOBAHN_IMAGE: &str = "crossbario/autobahn-testsuite@sha256:519915fb568b04c9383f70a1c405ae3ff44ab9e35835b085239c258b6fac3074";

/// Autobahn case patterns to run, separated by commas.
const CASES_ENV_VAR: &str = "GOLEM_AUTOBAHN_CASES";
/// Framing, control frames, fragmentation, UTF-8 validation and the close handshake.
const DEFAULT_CASES: &str = "1.*,2.*,3.*,4.*,5.*,6.*,7.*";
/// The edge does not negotiate the `permessage-deflate` extension (12 and 13), and closes a message
/// of 16 MiB with 1009, because its encoded item is above the limit of a durable stream (9.1.6 and
/// 9.2.6).
const EXCLUDED_CASES: [&str; 4] = ["12.*", "13.*", "9.1.6", "9.2.6"];

/// How long the removal of the container may delay the end of the test.
const REMOVAL_TIMEOUT: Duration = Duration::from_secs(30);

const ACCEPTED_BEHAVIORS: [&str; 3] = ["OK", "NON-STRICT", "INFORMATIONAL"];

async fn docker(args: &[&str]) -> Result<String, String> {
    let output = Command::new("docker")
        .args(args)
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|error| format!("docker {args:?}: {error}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        Err(format!(
            "docker {args:?}: {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ))
    }
}

/// A container that is removed with its anonymous volumes when the test ends, also when it fails or
/// times out.
struct Container(String);

impl Container {
    fn remove(&self) -> std::io::Result<ExitStatus> {
        let mut removal = std::process::Command::new("docker")
            .args(["rm", "--force", "--volumes", &self.0])
            .spawn()?;
        let deadline = Instant::now() + REMOVAL_TIMEOUT;
        loop {
            if let Some(status) = removal.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                removal.kill()?;
                removal.wait()?;
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        let removed = self.remove();
        if !removed.as_ref().is_ok_and(ExitStatus::success) {
            eprintln!("failed to remove container {}: {removed:?}", self.0);
        }
    }
}

/// Deploys an agent whose `/echo` route sends every message back unchanged.
///
/// The agent is ephemeral, so each case has its own. A durable agent would replay the cases before
/// it whenever a case pauses long enough to suspend it, and Autobahn allows an echo half a second.
async fn deploy_echo_route(ctx: &mut TestContext) {
    assert!(
        ctx.cli([flag::YES, cmd::NEW, "autobahn", flag::TEMPLATE, "rust"])
            .await
            .success_or_dump()
    );
    ctx.cd("autobahn");
    fs::write_str(
        ctx.cwd_path_join("src/counter_agent.rs"),
        indoc! {r#"
        use golem_rust::agentic::{AgentStream, spawn_local};
        use golem_rust::{WebSocketMessage, agent_definition, agent_implementation, endpoint};

        #[agent_definition(ephemeral, mount = "/autobahn")]
        pub trait EchoAgent {
            fn new() -> Self;

            #[endpoint(get = "/echo", mode = "webSocket")]
            fn echo(&self, input: AgentStream<WebSocketMessage>) -> AgentStream<WebSocketMessage>;
        }

        struct EchoAgentImpl;

        #[agent_implementation]
        impl EchoAgent for EchoAgentImpl {
            fn new() -> Self {
                Self
            }

            fn echo(&self, mut input: AgentStream<WebSocketMessage>) -> AgentStream<WebSocketMessage> {
                let (mut writer, output) = AgentStream::new();
                spawn_local(async move {
                    while let Some(Ok(message)) = input.next().await {
                        if writer.write_one(message).await.is_err() {
                            return;
                        }
                    }
                    let _ = writer.close().await;
                });
                output
            }
        }
        "#},
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
        manifestVersion: {version}
        app: autobahn
        environments:
          local:
            server: local
            componentPresets: release
            tools:
              defaults: []
        components:
          autobahn:rust-main:
            templates: rust
        httpApi:
          deployments:
            local:
              - domain: localhost:9006
                agents:
                  EchoAgent: {{}}
    "#, version = versions::sdk::MANIFEST},
    )
    .unwrap();
    assert!(ctx.cli([cmd::DEPLOY, flag::YES]).await.success_or_dump());
}

/// Runs the cases against `url`, and returns the result of each case by its number.
async fn run_fuzzing_client(
    directory: &Path,
    url: &str,
    cases: &[&str],
) -> Result<BTreeMap<String, Value>, String> {
    let config = directory.join("fuzzingclient.json");
    fs::write_str(
        &config,
        json!({
            "outdir": "/reports",
            "servers": [{"agent": "golem", "url": url}],
            "cases": cases,
            "exclude-cases": EXCLUDED_CASES,
            "exclude-agent-cases": {},
        })
        .to_string(),
    )
    .unwrap();
    let container = Container(
        docker(&[
            "create",
            "--network",
            "host",
            AUTOBAHN_IMAGE,
            "wstest",
            "--mode",
            "fuzzingclient",
            "--spec",
            "/fuzzingclient.json",
        ])
        .await?,
    );
    // Copies work with every Docker context, and leave no files of another user behind.
    docker(&[
        "cp",
        config.to_str().unwrap(),
        &format!("{}:/fuzzingclient.json", container.0),
    ])
    .await?;
    let output = docker(&["start", "--attach", &container.0]).await?;
    docker(&[
        "cp",
        &format!("{}:/reports", container.0),
        directory.to_str().unwrap(),
    ])
    .await?;
    let index: Value =
        serde_json::from_str(&fs::read_to_string(directory.join("reports/index.json")).unwrap())
            .unwrap();
    let results: BTreeMap<String, Value> =
        serde_json::from_value(index["golem"].clone()).unwrap_or_default();
    // The client stops at the first connection that fails, and still reports success.
    let selected = selected_cases(&output);
    if selected.is_empty() || !selected.iter().eq(results.keys()) {
        return Err(format!(
            "Autobahn selected {} cases and reported {}:\n{output}",
            selected.len(),
            results.len()
        ));
    }
    Ok(results)
}

/// The cases that the client printed as `Cases = ['1.1.1', '1.1.2']` after it applied the
/// exclusions.
fn selected_cases(output: &str) -> BTreeSet<String> {
    output
        .lines()
        .find_map(|line| line.strip_prefix("Cases = [")?.strip_suffix(']'))
        .unwrap_or_default()
        .split(", ")
        .map(|case| case.trim_matches('\'').to_string())
        .filter(|case| !case.is_empty())
        .collect()
}

#[test]
#[timeout("60 minutes")]
async fn autobahn_accepts_an_echo_route(_tracing: &Tracing) {
    if let Err(error) = docker(&["info"]).await {
        assert!(
            std::env::var_os("CI").is_none(),
            "the Autobahn test suite needs Docker: {error}"
        );
        eprintln!("SKIPPED: the Autobahn test suite needs Docker: {error}");
        return;
    }
    let selection = std::env::var(CASES_ENV_VAR).unwrap_or_else(|_| DEFAULT_CASES.to_string());
    let cases = selection.split(',').collect::<Vec<_>>();

    let mut ctx = TestContext::new();
    ctx.start_server().await;
    deploy_echo_route(&mut ctx).await;
    let url = format!("ws://localhost:{}/autobahn/echo", ctx.custom_request_port());
    let directory = tempfile::tempdir().unwrap();
    let results = run_fuzzing_client(directory.path(), &url, &cases)
        .await
        .unwrap();

    let accepted = |result: &Value, field: &str| {
        result[field]
            .as_str()
            .is_some_and(|behavior| ACCEPTED_BEHAVIORS.contains(&behavior))
    };
    let failures = results
        .iter()
        .filter(|(_, result)| !accepted(result, "behavior") || !accepted(result, "behaviorClose"))
        .map(|(case, result)| {
            let report = directory
                .path()
                .join("reports")
                .join(result["reportfile"].as_str().unwrap());
            let report: Value = serde_json::from_str(&fs::read_to_string(report).unwrap()).unwrap();
            format!(
                "{case}: {} / {}: {} {}",
                result["behavior"],
                result["behaviorClose"],
                report["result"],
                report["resultClose"]
            )
        })
        .collect::<Vec<_>>();
    assert!(
        failures.is_empty(),
        "{} of {} cases failed:\n{}",
        failures.len(),
        results.len(),
        failures.join("\n")
    );
}
