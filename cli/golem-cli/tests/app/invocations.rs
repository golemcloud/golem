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

use crate::Tracing;
use crate::app::{Output, TestContext, cmd, flag, replace_strings_in_file};
use serde_json::Value;
use std::collections::HashSet;
use test_r::{inherit_test_dep, test, timeout};
use uuid::Uuid;

inherit_test_dep!(Tracing);

const INVOCATION: &str = "invocation";

fn single_json(outputs: &Output) -> Value {
    let mut documents = outputs.stdout_json::<Value>();
    assert_eq!(documents.len(), 1, "{documents:?}");
    documents.remove(0)
}

#[test]
#[timeout("15 minutes")]
async fn invocation_commands_get_list_and_cancel(_tracing: &Tracing) {
    let mut ctx = TestContext::new();
    let app_name = "invocations";

    ctx.start_server().await;
    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "rust"])
        .await;
    assert!(outputs.success_or_dump());
    ctx.cd(app_name);
    replace_strings_in_file(
        ctx.cwd_path_join("src/counter_agent.rs"),
        &[
            ("fn new(", "async fn new("),
            (
                "        Self {\n            _name: name,",
                r#"        if name == "failed-constructor" {
            panic!("constructor rejected");
        }
        if name == "blocked-constructor" {
            let promise = golem_rust::create_promise().await;
            golem_rust::await_promise(&promise).await;
        }
        Self {
            _name: name,"#,
            ),
        ],
    )
    .unwrap();
    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    let agent = format!("CounterAgent(\"{}\")", Uuid::new_v4());

    // A completed invocation, selected by its key, shows its result.
    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "--idempotency-key",
            "completed-key",
            &agent,
            "increment",
        ])
        .await;
    assert!(outputs.success_or_dump());
    let outputs = ctx
        .cli([
            flag::FORMAT,
            "json",
            INVOCATION,
            cmd::GET,
            "--agent",
            &agent,
            "--idempotency-key",
            "completed-key",
        ])
        .await;
    assert!(outputs.success_or_dump());
    let completed = single_json(&outputs);
    assert_eq!(completed["$type"], "invocation.get");
    assert_eq!(completed["summary"]["state"], "completed");
    assert_eq!(completed["summary"]["operation"], "increment");
    assert_eq!(completed["result"]["type"], "Method");
    assert_eq!(completed["caller"]["original"]["kind"], "account");
    assert_eq!(
        completed["caller"]["original"],
        completed["caller"]["immediate"]
    );
    let account_id = completed["caller"]["original"]["accountId"]
        .as_str()
        .unwrap();
    let completed_id = completed["summary"]["invocationId"]
        .as_str()
        .unwrap()
        .to_string();

    // The same invocation, selected by its ID.
    let outputs = ctx
        .cli([flag::FORMAT, "json", INVOCATION, cmd::GET, &completed_id])
        .await;
    assert!(outputs.success_or_dump());
    let by_id = single_json(&outputs);
    assert_eq!(by_id["summary"], completed["summary"]);
    assert_eq!(by_id["caller"], completed["caller"]);
    let outputs = ctx
        .cli([INVOCATION, cmd::GET, &completed_id, "--show-claims"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains("original caller:"));
    assert!(outputs.stdout_contains("immediate caller:"));
    assert!(outputs.stdout_contains(format!("account {account_id} (api token)")));

    // The same key used for a second method selects one invocation per method: `get` shows both,
    // each as `--method` selects it, and `cancel` needs `--method`.
    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "--idempotency-key",
            "completed-key",
            &agent,
            "value",
        ])
        .await;
    assert!(outputs.success_or_dump());
    let get_by_key = |method: Option<&'static str>| {
        let mut args = vec![
            flag::FORMAT,
            "json",
            INVOCATION,
            cmd::GET,
            "--agent",
            agent.as_str(),
            "--idempotency-key",
            "completed-key",
        ];
        if let Some(method) = method {
            args.extend(["--method", method]);
        }
        args.into_iter().map(str::to_string).collect::<Vec<_>>()
    };
    let outputs = ctx.cli(get_by_key(None)).await;
    assert!(outputs.success_or_dump());
    let matches = single_json(&outputs);
    assert_eq!(matches["$type"], "invocation.get-matches");
    let matches = matches["invocations"].as_array().unwrap().clone();
    assert!(
        matches
            .iter()
            .all(|invocation| invocation["caller"] == completed["caller"])
    );
    let mut operations = matches
        .iter()
        .map(|invocation| {
            invocation["summary"]["operation"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect::<Vec<_>>();
    operations.sort();
    assert_eq!(operations, vec!["increment", "value"]);
    for method in ["increment", "value"] {
        let outputs = ctx.cli(get_by_key(Some(method))).await;
        assert!(outputs.success_or_dump());
        let selected = single_json(&outputs);
        assert_eq!(selected["$type"], "invocation.get");
        assert!(
            matches
                .iter()
                .any(|invocation| invocation["summary"] == selected["summary"]),
            "{method}: {selected:?} in {matches:?}"
        );
    }
    let outputs = ctx
        .cli([
            INVOCATION,
            "cancel",
            "--agent",
            &agent,
            "--idempotency-key",
            "completed-key",
        ])
        .await;
    assert!(!outputs.success());

    // A call scheduled for later is `scheduled` until it is cancelled.
    let schedule_at = (jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1)).to_string();
    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "--trigger",
            "--schedule-at",
            &schedule_at,
            "--idempotency-key",
            "scheduled-key",
            &agent,
            "increment",
        ])
        .await;
    assert!(outputs.success_or_dump());
    let get_scheduled = [
        flag::FORMAT,
        "json",
        INVOCATION,
        cmd::GET,
        "--agent",
        &agent,
        "--idempotency-key",
        "scheduled-key",
    ];
    let outputs = ctx.cli(get_scheduled).await;
    assert!(outputs.success_or_dump());
    let scheduled = single_json(&outputs);
    assert_eq!(scheduled["summary"]["state"], "scheduled");
    assert_eq!(scheduled["result"], Value::Null);
    assert_eq!(scheduled["caller"], completed["caller"]);
    let scheduled_id = scheduled["summary"]["invocationId"].as_str().unwrap();

    // The state filter finds only the scheduled call.
    let outputs = ctx
        .cli([
            flag::FORMAT,
            "json",
            INVOCATION,
            cmd::LIST,
            "--agent",
            &agent,
            "--status",
            "scheduled",
        ])
        .await;
    assert!(outputs.success_or_dump());
    let only_scheduled = single_json(&outputs);
    assert_eq!(only_scheduled["$type"], "invocation.list");
    let ids = only_scheduled["invocations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|invocation| invocation["invocationId"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(ids, vec![scheduled_id]);

    // Pages of one return every invocation once: the constructor run and the three calls.
    let mut listed = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut args = vec![
            flag::FORMAT,
            "json",
            INVOCATION,
            cmd::LIST,
            "--agent",
            &agent,
            "--page-size",
            "1",
        ];
        if let Some(cursor) = &cursor {
            args.extend(["--cursor", cursor.as_str()]);
        }
        let outputs = ctx.cli(args).await;
        assert!(outputs.success_or_dump());
        let page = single_json(&outputs);
        let invocations = page["invocations"].as_array().unwrap();
        assert!(invocations.len() <= 1);
        listed.extend(
            invocations
                .iter()
                .map(|invocation| invocation["invocationId"].as_str().unwrap().to_string()),
        );
        match page["nextCursor"].as_str() {
            Some(next) => cursor = Some(next.to_string()),
            None => break,
        }
        assert!(listed.len() <= 4, "{listed:?}");
    }
    assert_eq!(listed.len(), 4, "{listed:?}");
    assert_eq!(listed.iter().collect::<HashSet<_>>().len(), 4);
    assert!(listed.contains(&completed_id));
    assert!(listed.iter().any(|id| id == scheduled_id));

    for (address, expected_state) in [
        (agent.as_str(), "completed"),
        ("CounterAgent(\"failed-constructor\")", "failed"),
        ("CounterAgent(\"blocked-constructor\")", "running"),
    ] {
        if expected_state == "failed" {
            let outputs = ctx.cli([flag::YES, cmd::AGENT, "upsert", address]).await;
            assert!(!outputs.success(), "the constructor must fail");
        } else if expected_state == "running" {
            let outputs = ctx
                .cli([
                    flag::YES,
                    cmd::AGENT,
                    cmd::INVOKE,
                    "--trigger",
                    address,
                    "increment",
                ])
                .await;
            assert!(outputs.success_or_dump());
        }
        let outputs = ctx
            .cli([flag::FORMAT, "json", cmd::AGENT, cmd::GET, address])
            .await;
        assert!(outputs.success_or_dump());
        let metadata = single_json(&outputs)["metadata"].clone();
        let fingerprint: Uuid = metadata["fingerprint"].as_str().unwrap().parse().unwrap();
        let expected_id = format!(
            "{}.{}",
            metadata["agentId"].as_str().unwrap(),
            Uuid::new_v5(&fingerprint, b"constructor")
        );
        let outputs = ctx
            .cli([
                flag::FORMAT,
                "json",
                INVOCATION,
                cmd::LIST,
                "--agent",
                address,
                "--kind",
                "constructor",
            ])
            .await;
        assert!(outputs.success_or_dump());
        let listed = single_json(&outputs);
        let constructors = listed["invocations"].as_array().unwrap();
        assert_eq!(constructors.len(), 1, "{listed}");
        assert_eq!(constructors[0]["invocationId"], expected_id);
        let outputs = ctx
            .cli([flag::FORMAT, "json", INVOCATION, cmd::GET, &expected_id])
            .await;
        assert!(outputs.success_or_dump());
        let got = single_json(&outputs);
        assert_eq!(got["summary"]["invocationId"], expected_id);
        if expected_state == "running" {
            assert!(
                matches!(
                    got["summary"]["state"].as_str(),
                    Some("pending" | "running" | "waiting")
                ),
                "{got}"
            );
        } else {
            assert_eq!(got["summary"]["state"], expected_state);
        }
        if expected_state == "failed" {
            assert_eq!(got["result"]["type"], "Failure");
            assert!(
                got["result"]["error"]
                    .as_str()
                    .unwrap()
                    .contains("constructor rejected"),
                "{got}"
            );
        }
    }

    // Cancel exits 0 and reports `cancelled`; get then exits 130.
    let outputs = ctx
        .cli([
            flag::FORMAT,
            "json",
            INVOCATION,
            "cancel",
            "--agent",
            &agent,
            "--idempotency-key",
            "scheduled-key",
        ])
        .await;
    assert!(outputs.success_or_dump());
    let cancelled = single_json(&outputs);
    assert_eq!(cancelled["$type"], "invocation.cancel");
    assert_eq!(cancelled["state"], "cancelled");
    let outputs = ctx.cli(get_scheduled).await;
    assert_eq!(outputs.exit_code(), Some(130));
    let cancelled = single_json(&outputs);
    assert_eq!(cancelled["summary"]["state"], "cancelled");
    assert_eq!(cancelled["caller"], completed["caller"]);

    // Cancelling a finished invocation keeps its state.
    let outputs = ctx
        .cli([flag::FORMAT, "json", INVOCATION, "cancel", &completed_id])
        .await;
    assert!(outputs.success_or_dump());
    assert_eq!(single_json(&outputs)["state"], "completed");

    // An unknown key is an error.
    let outputs = ctx
        .cli([
            INVOCATION,
            cmd::GET,
            "--agent",
            &agent,
            "--idempotency-key",
            "unknown-key",
        ])
        .await;
    assert!(!outputs.success());

    // The old command is gone.
    let outputs = ctx
        .cli([cmd::AGENT, "cancel-invocation", &agent, "scheduled-key"])
        .await;
    assert!(!outputs.success());
}

/// Replaces the generated manifest, because the agents of these tests have no HTTP mount.
fn write_manifest_without_http_api(ctx: &TestContext, app_name: &str) {
    golem_cli::fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        indoc::formatdoc! { r#"
            manifestVersion: {MANIFEST_VERSION}

            app: {app_name}

            tools:
              bash:
                release: {{ account: builtin-tool-owner@golem.cloud, name: bash, version: "{bash_version}" }}
                filesystemAccess: allowed

            environments:
              local:
                server: local
                componentPresets: debug

            components:
              {app_name}:rust-main:
                templates: rust
        "#, MANIFEST_VERSION = golem_cli::versions::sdk::MANIFEST, bash_version = golem_common::model::tool::BUILTIN_BASH_TOOL_VERSION },
    )
    .unwrap();
}

/// An invocation whose background work fails the agent after the result is `background-failed`:
/// the invoke by key, which goes through the invocation session, prints the result and exits 0,
/// `invocation get` shows the recorded result and the error, the state filter finds it, a
/// same-key `agent invoke` by agent ID prints the result with a warning and exits 0. A method
/// that fails before its result still fails the invoke by key and by agent ID.
#[test]
#[timeout("15 minutes")]
async fn invocation_commands_show_a_background_failure(_tracing: &Tracing) {
    let mut ctx = TestContext::new();
    let app_name = "invocations-background";

    ctx.start_server().await;
    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "rust"])
        .await;
    assert!(outputs.success_or_dump());
    ctx.cd(app_name);
    write_manifest_without_http_api(&ctx, app_name);
    golem_cli::fs::write_str(
        ctx.cwd_path_join("src/counter_agent.rs"),
        indoc::indoc! { r#"
            use golem_rust::agentic::spawn_local;
            use golem_rust::{agent_definition, agent_implementation};

            #[agent_definition(serial = true)]
            pub trait CounterAgent {
                fn new(name: String) -> Self;
                async fn fail_in_background(&self) -> String;
                async fn fail_before_result(&self) -> String;
            }

            struct CounterImpl {
                _name: String,
            }

            #[agent_implementation]
            impl CounterAgent for CounterImpl {
                fn new(name: String) -> Self {
                    Self { _name: name }
                }

                async fn fail_in_background(&self) -> String {
                    spawn_local(async {
                        golem_rust::wasip3::clocks::monotonic_clock::wait_for(500_000_000).await;
                        panic!("background work failed after the result");
                    });
                    "returned".to_string()
                }

                async fn fail_before_result(&self) -> String {
                    panic!("failed before the result");
                }
            }
        "# },
    )
    .unwrap();
    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    let agent = format!("CounterAgent(\"{}\")", Uuid::new_v4());
    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "--idempotency-key",
            "background-key",
            &agent,
            "fail_in_background",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        outputs.stdout_contains("returned"),
        "the invoke prints the result"
    );

    let get = [
        flag::FORMAT,
        "json",
        INVOCATION,
        cmd::GET,
        "--agent",
        agent.as_str(),
        "--idempotency-key",
        "background-key",
    ];
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let failed = loop {
        let outputs = ctx.cli(get).await;
        assert!(outputs.success_or_dump());
        let got = single_json(&outputs);
        if got["summary"]["state"] == "background-failed" {
            break got;
        }
        assert_eq!(got["summary"]["state"], "completed", "{got:?}");
        assert!(
            std::time::Instant::now() < deadline,
            "the invocation did not become background-failed: {got:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    };
    assert_eq!(failed["result"]["type"], "BackgroundFailure");
    assert!(
        failed["result"]["value"]
            .to_string()
            .contains("\"returned\""),
        "the background failure keeps the recorded result: {failed:?}"
    );
    assert!(
        failed["result"]["error"]
            .as_str()
            .unwrap()
            .contains("background work failed after the result"),
        "{failed:?}"
    );
    let agent_id = failed["summary"]["agentId"].as_str().unwrap().to_string();

    let outputs = ctx
        .cli([
            flag::FORMAT,
            "json",
            INVOCATION,
            cmd::LIST,
            "--agent",
            &agent,
            "--status",
            "background-failed",
        ])
        .await;
    assert!(outputs.success_or_dump());
    let listed = single_json(&outputs);
    assert_eq!(
        listed["invocations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|invocation| invocation["invocationId"].clone())
            .collect::<Vec<_>>(),
        vec![failed["summary"]["invocationId"].clone()]
    );

    // The same key by agent ID goes through the REST invoke, which reports the failure.
    let outputs = ctx
        .cli([
            flag::FORMAT,
            "json",
            cmd::AGENT,
            cmd::INVOKE,
            "--idempotency-key",
            "background-key",
            &agent_id,
            "fail_in_background",
        ])
        .await;
    assert!(outputs.success_or_dump());
    let invoked = single_json(&outputs);
    assert_eq!(invoked["$type"], "agent.invoke");
    assert!(
        invoked["backgroundFailure"]
            .as_str()
            .is_some_and(|failure| failure.contains("background work failed after the result")),
        "{invoked:?}"
    );
    let outputs = ctx
        .cli([
            cmd::AGENT,
            cmd::INVOKE,
            "--idempotency-key",
            "background-key",
            &agent_id,
            "fail_in_background",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        outputs.stderr_contains("failed during the background work")
            || outputs.stdout_contains("failed during the background work"),
        "the text output warns about the background failure"
    );

    let failing = format!("CounterAgent(\"{}\")", Uuid::new_v4());
    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "--idempotency-key",
            "failing-key",
            &failing,
            "fail_before_result",
        ])
        .await;
    assert!(
        !outputs.success(),
        "a failure before the result fails the invoke"
    );
    assert!(
        outputs.stderr_contains("failed before the result"),
        "the invoke reports the failure"
    );
    let outputs = ctx
        .cli([
            flag::FORMAT,
            "json",
            INVOCATION,
            cmd::GET,
            "--agent",
            failing.as_str(),
            "--idempotency-key",
            "failing-key",
        ])
        .await;
    assert!(outputs.success_or_dump());
    let failed = single_json(&outputs);
    assert_eq!(failed["summary"]["state"], "failed", "{failed:?}");
    let failing_id = failed["summary"]["agentId"].as_str().unwrap().to_string();
    let outputs = ctx
        .cli([
            cmd::AGENT,
            cmd::INVOKE,
            "--idempotency-key",
            "failing-key",
            &failing_id,
            "fail_before_result",
        ])
        .await;
    assert!(
        !outputs.success(),
        "a same-key invoke by agent ID of a failed invocation fails"
    );
    assert!(
        outputs.stderr_contains("failed before the result"),
        "a same-key invoke by agent ID reports the recorded failure"
    );
}

/// `invocation cancel` records a request for a running invocation and returns at once; with
/// `--await` it waits for the outcome. It exits 0 when the invocation ends `cancelled` or, for
/// code that ignores the request, `completed`, and nonzero when it ends `failed`.
#[test]
#[timeout("15 minutes")]
async fn invocation_cancel_awaits_the_outcome_of_a_running_invocation(_tracing: &Tracing) {
    let mut ctx = TestContext::new();
    let app_name = "invocations-cancel-running";

    ctx.start_server().await;
    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "rust"])
        .await;
    assert!(outputs.success_or_dump());
    ctx.cd(app_name);
    write_manifest_without_http_api(&ctx, app_name);
    golem_cli::fs::write_str(
        ctx.cwd_path_join("src/counter_agent.rs"),
        indoc::indoc! { r#"
            use golem_rust::agentic::{Cancelled, InvocationContext};
            use golem_rust::{agent_definition, agent_implementation};

            #[agent_definition(serial = true)]
            pub trait CounterAgent {
                fn new(name: String) -> Self;
                async fn wait_for_cancel(&self, ctx: InvocationContext) -> Result<String, Cancelled>;
                async fn ignore_cancel(&self, ctx: InvocationContext) -> String;
                async fn fail_on_cancel(&self, ctx: InvocationContext) -> Result<String, String>;
            }

            struct CounterImpl {
                _name: String,
            }

            #[agent_implementation]
            impl CounterAgent for CounterImpl {
                fn new(name: String) -> Self {
                    Self { _name: name }
                }

                async fn wait_for_cancel(&self, ctx: InvocationContext) -> Result<String, Cancelled> {
                    Err(ctx.signal().cancelled().await)
                }

                async fn ignore_cancel(&self, ctx: InvocationContext) -> String {
                    let _ = ctx.signal().cancelled().await;
                    "finished anyway".to_string()
                }

                async fn fail_on_cancel(&self, ctx: InvocationContext) -> Result<String, String> {
                    let _ = ctx.signal().cancelled().await;
                    panic!("failed after the request");
                }
            }
        "# },
    )
    .unwrap();
    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    let start = async |ctx: &mut TestContext, agent: &str, method: &str| {
        let key = format!("{method}-key");
        let outputs = ctx
            .cli([
                flag::YES,
                cmd::AGENT,
                cmd::INVOKE,
                "--trigger",
                "--idempotency-key",
                &key,
                agent,
                method,
            ])
            .await;
        assert!(outputs.success_or_dump());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            let outputs = ctx
                .cli([
                    flag::FORMAT,
                    "json",
                    INVOCATION,
                    cmd::GET,
                    "--agent",
                    agent,
                    "--idempotency-key",
                    &key,
                ])
                .await;
            assert!(outputs.success_or_dump());
            let got = single_json(&outputs);
            if matches!(
                got["summary"]["state"].as_str(),
                Some("running" | "waiting")
            ) {
                break got["summary"]["invocationId"].as_str().unwrap().to_string();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the invocation did not start: {got:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
    };

    // Without `--await` the request is recorded and the command returns at once: it reports
    // the request while the invocation still runs, or the cancelled end when the invocation
    // already reacted.
    let agent = format!("CounterAgent(\"{}\")", Uuid::new_v4());
    let id = start(&mut ctx, &agent, "wait_for_cancel").await;
    let outputs = ctx
        .cli([flag::FORMAT, "json", INVOCATION, "cancel", &id])
        .await;
    assert!(outputs.success_or_dump());
    let requested = single_json(&outputs);
    assert!(
        (matches!(requested["state"].as_str(), Some("running" | "waiting"))
            && requested["cancelRequested"] == true)
            || requested["state"] == "cancelled",
        "{requested:?}"
    );
    let outputs = ctx
        .cli([flag::FORMAT, "json", INVOCATION, "cancel", "--await", &id])
        .await;
    assert!(outputs.success_or_dump());
    assert_eq!(single_json(&outputs)["state"], "cancelled");

    // Code that ignores the request completes, and `--await` reports that and exits 0.
    let agent = format!("CounterAgent(\"{}\")", Uuid::new_v4());
    let id = start(&mut ctx, &agent, "ignore_cancel").await;
    let outputs = ctx
        .cli([flag::FORMAT, "json", INVOCATION, "cancel", "--await", &id])
        .await;
    assert!(outputs.success_or_dump());
    assert_eq!(single_json(&outputs)["state"], "completed");

    // An invocation that fails after the request makes `--await` exit nonzero.
    let agent = format!("CounterAgent(\"{}\")", Uuid::new_v4());
    let id = start(&mut ctx, &agent, "fail_on_cancel").await;
    let outputs = ctx
        .cli([flag::FORMAT, "json", INVOCATION, "cancel", "--await", &id])
        .await;
    assert!(!outputs.success(), "a failed outcome exits nonzero");
    assert_eq!(single_json(&outputs)["state"], "failed");
}
