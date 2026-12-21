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

//! An oplog processor that an application installs from a file package: its pinned selection,
//! its delivery to one agent at a time, and the commands that toggle it.

use crate::Tracing;
use crate::app::{TestContext, cmd, flag};
use crate::workspace_path;
use axum::Router;
use axum::body::Bytes;
use axum::routing::post;
use golem_cli::{fs, versions};
use golem_common::model::oplog::PublicOplogEntry;
use indoc::{formatdoc, indoc};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::Notify;

inherit_test_dep!(Tracing);

const PROCESSOR_COMPONENT: &str = "oplog:processor";
const INSTALLATION: &str = "audit";
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(120);

/// What the oplog processor test component posts for each batch of one agent's oplog.
#[derive(Clone, Debug, serde::Deserialize)]
struct Batch {
    source_worker_id: String,
    first_entry_index: Value,
    entry_count: u64,
    invocations: Vec<Invocation>,
    settings: Option<serde_json::Value>,
    secret_probe: Option<serde_json::Value>,
}

impl Batch {
    fn rust_first_entry_index(&self) -> u64 {
        self.first_entry_index
            .as_u64()
            .expect("Rust processor reports a numeric first entry index")
    }
}

#[derive(Clone, Debug, serde::Deserialize)]
struct Invocation {
    fn_name: String,
}

/// The processor's callback endpoint. It keeps every batch it receives.
struct Callbacks {
    url: String,
    batches: Arc<Mutex<Vec<Batch>>>,
    delivered: Arc<Notify>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Callbacks {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Callbacks {
    async fn start() -> Self {
        let batches: Arc<Mutex<Vec<Batch>>> = Arc::default();
        let received = batches.clone();
        let delivered = Arc::new(Notify::new());
        let notify = delivered.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let router = Router::new().route(
            "/callback",
            post(move |body: Bytes| async move {
                received
                    .lock()
                    .unwrap()
                    .push(serde_json::from_slice(&body).unwrap());
                notify.notify_one();
                "ok"
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            url: format!("http://127.0.0.1:{port}/callback"),
            batches,
            delivered,
            server,
        }
    }

    /// The names of the methods that the processor was told about for one agent, in delivery order.
    fn methods_of(&self, agent_id: &str) -> Vec<String> {
        Self::methods(
            self.batches
                .lock()
                .unwrap()
                .iter()
                .filter(|batch| batch.source_worker_id == agent_id),
        )
    }

    fn methods<'a>(batches: impl IntoIterator<Item = &'a Batch>) -> Vec<String> {
        batches
            .into_iter()
            .flat_map(|batch| &batch.invocations)
            .map(|invocation| invocation.fn_name.replace('_', "-"))
            .collect()
    }

    async fn wait_for_method(&self, agent_id: &str, method: &str) {
        tokio::time::timeout(DELIVERY_TIMEOUT, async {
            while !self.methods_of(agent_id).iter().any(|m| m == method) {
                self.delivered.notified().await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "{method} of {agent_id} was not delivered: {:?}",
                self.methods_of(agent_id)
            );
        });
    }
}

fn environment(version: &str) -> String {
    formatdoc! {r#"
        manifestVersion: {version}
        environments:
          local:
            server: local
    "#, version = version}
}

/// The environment of an app with the counters component, whose agents bind the built-in `bash` tool.
fn counters_environment(version: &str) -> String {
    formatdoc! {r#"
        {environment}tools:
          bash:
            release: {{ account: {account}, name: bash, version: "{bash_version}" }}
            filesystemAccess: allowed
    "#,
        environment = environment(version),
        account = golem_common::model::tool::BUILTIN_TOOL_OWNER_ACCOUNT_EMAIL,
        bash_version = golem_common::model::tool::BUILTIN_BASH_TOOL_VERSION,
    }
}

fn fixture(name: &str) -> std::path::PathBuf {
    let path = workspace_path().join("test-components").join(name);
    assert!(path.is_file(), "build test-components/{name} first");
    path
}

/// Packs the prebuilt processor Wasm as version `version` of the package `audit-processor`.
async fn pack_processor(ctx: &mut TestContext, version: &str, output: &str) {
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            {environment}app: audit-processor-publisher
            package: {{ name: audit-processor, version: {version} }}
            components:
              {PROCESSOR_COMPONENT}:
                componentWasm: processor.wasm
        "#, environment = environment(versions::sdk::MANIFEST)},
    )
    .unwrap();
    assert!(ctx.cli([cmd::BUILD, flag::YES]).await.success_or_dump());
    assert!(
        ctx.cli(["package", "pack", "--output", output])
            .await
            .success_or_dump()
    );
}

async fn json(ctx: &TestContext, args: &[&str]) -> Vec<Value> {
    let mut args = args.to_vec();
    args.extend([flag::FORMAT, "json"]);
    let output = ctx.cli(args).await;
    assert!(output.success_or_dump());
    output.stdout_json()
}

#[test]
#[timeout("10 minutes")]
async fn sdk_processors_read_installation_config() -> anyhow::Result<()> {
    let variants = [
        (
            "rust",
            "oplog_processor_release.wasm",
            "callback-url",
            11,
            "rust-default",
        ),
        (
            "ts",
            "oplog_processor_ts.wasm",
            "callbackUrl",
            17,
            "sdk-default",
        ),
        (
            "effect",
            "oplog_processor_effect.wasm",
            "callbackUrl",
            17,
            "sdk-default",
        ),
        (
            "go",
            "oplog_processor_go.wasm",
            "callbackUrl",
            7,
            "go-default",
        ),
        (
            "scala",
            "oplog_processor_scala_release.wasm",
            "callbackUrl",
            16,
            "scala-default",
        ),
        (
            "moonbit",
            "oplog_processor_moonbit_release.wasm",
            "callback-url",
            10,
            "moonbit-default",
        ),
    ];
    let mut ctx = TestContext::new();
    ctx.start_server().await;
    let mut manifest = counters_environment(versions::sdk::MANIFEST);
    manifest.push_str("app: processor-sdk-contract\ncomponents:\n  it:agent-counters:\n    componentWasm: counter.wasm\n");
    std::fs::copy(
        fixture("it_agent_counters_release.wasm"),
        ctx.cwd_path_join("counter.wasm"),
    )?;
    fs::write_str(ctx.cwd_path_join("fixture-config.txt"), "processor fixture")?;

    for (sdk, wasm, ..) in variants {
        let file = format!("{sdk}.wasm");
        std::fs::copy(fixture(wasm), ctx.cwd_path_join(&file))?;
        manifest.push_str(&format!("  oplog:{sdk}:\n    componentWasm: {file}\n"));
    }
    manifest.push_str(indoc! {"
        agents:
          PackageFileAgent:
            config:
              file: ./fixture-config.txt
              text: processor fixture
          Counter:
            plugins:
    "});
    let mut callbacks = Vec::new();
    for (index, (sdk, _, callback_field, default_limit, default_label)) in
        variants.into_iter().enumerate()
    {
        for (suffix, limit, labels) in [
            ("default", default_limit, vec![default_label]),
            ("override", 23 + index, vec![sdk, "configured"]),
        ] {
            let name = format!("{sdk}-{suffix}");
            let callback = Callbacks::start().await;
            let url = &callback.url;
            manifest.push_str(&format!(
                "      - installationName: {name}\n        component: oplog:{sdk}\n        parameters:\n          {callback_field}: {url}\n"
            ));
            if suffix == "override" {
                let labels = labels.join(", ");
                manifest.push_str(&format!(
                    "          settings: {{ batchLimit: {limit}, labels: [{labels}] }}\n"
                ));
            }
            let expected = serde_json::json!({"batch_limit": limit, "labels": labels});
            callbacks.push((name, callback, expected));
        }
    }
    fs::write_str(ctx.cwd_path_join("golem.yaml"), manifest)?;
    assert!(ctx.cli([cmd::DEPLOY, flag::YES]).await.success_or_dump());

    let key = r#"Counter("sdk-settings")"#;
    let created = json(&ctx, &[cmd::AGENT, cmd::CREATE, key, "--keyed"]).await;
    let id = created
        .iter()
        .find_map(|doc| doc["agentId"].as_str())
        .expect("agent ID");
    assert!(
        ctx.cli([cmd::AGENT, cmd::INVOKE, key, "increment"])
            .await
            .success_or_dump()
    );
    for (name, callback, expected) in &callbacks {
        callback.wait_for_method(id, "increment").await;
        let batches = callback.batches.lock().unwrap();
        assert!(
            batches.iter().any(|batch| {
                batch.source_worker_id == id
                    && batch
                        .invocations
                        .iter()
                        .any(|inv| inv.fn_name == "increment")
            }),
            "{name} did not receive increment: {batches:?}"
        );
        for batch in batches.iter().filter(|batch| batch.source_worker_id == id) {
            assert_eq!(batch.settings.as_ref(), Some(expected), "{name}: {batch:?}");
        }
    }
    Ok(())
}

/// The processor installation `audit` of the `Counter` agent type, as `golem component get`
/// prints it for the counters component.
async fn counter_installation(ctx: &TestContext) -> Value {
    fn find(value: &Value) -> Option<Value> {
        match value {
            Value::Object(map) => {
                if map.get("installationName").and_then(Value::as_str) == Some(INSTALLATION) {
                    return Some(value.clone());
                }
                map.values().find_map(find)
            }
            Value::Array(items) => items.iter().find_map(find),
            _ => None,
        }
    }
    json(ctx, &[cmd::COMPONENT, "get", "it:agent-counters"])
        .await
        .iter()
        .find_map(find)
        .expect("the deployed counters component installs the processor")
}

/// The processor Wasm with a custom section appended, so that it is another binary that behaves
/// the same.
fn with_marker(wasm: &[u8], marker: &[u8]) -> Vec<u8> {
    let name = b"golem-test-marker";
    let size = 1 + name.len() + marker.len();
    assert!(size < 128);
    let mut changed = wasm.to_vec();
    changed.extend([0, size as u8, name.len() as u8]);
    changed.extend(name);
    changed.extend(marker);
    changed
}

/// How the deployment reports the processor component, as `golem component get` prints it.
async fn deployed_installation(ctx: &TestContext) -> Value {
    let components = json(ctx, &[cmd::COMPONENT, "get", PROCESSOR_COMPONENT]).await;
    components
        .into_iter()
        .next()
        .expect("the processor component")
}

async fn toggle(ctx: &TestContext, command: &str, agent: &str) -> Value {
    json(
        ctx,
        &[cmd::AGENT, command, "--processor-name", INSTALLATION, agent],
    )
    .await
    .into_iter()
    .next()
    .expect("the toggle result")
}

fn lock_and_manifest(dir: &Path) -> (String, String) {
    (
        std::fs::read_to_string(dir.join("golem.lock")).unwrap(),
        std::fs::read_to_string(dir.join("golem.yaml")).unwrap(),
    )
}

/// The deployed revision of the counters component, which installs the processor.
async fn consumer_revision(ctx: &TestContext) -> u64 {
    json(ctx, &[cmd::COMPONENT, "get", "it:agent-counters"])
        .await
        .iter()
        .find_map(|component| component["componentRevision"].as_u64())
        .expect("the counters component revision")
}

#[test]
#[timeout("20 minutes")]
async fn processor_installed_from_a_file_package_is_toggled_per_agent_and_stays_pinned()
-> anyhow::Result<()> {
    let processor = fixture("oplog_processor_release.wasm");
    let counters = fixture("it_agent_counters_release.wasm");

    let mut ctx = TestContext::new();
    ctx.start_server().await;
    let callbacks = Callbacks::start().await;
    let second_callbacks = Callbacks::start().await;

    // The publisher packs the processor twice: version 1.0.0, and a distinct newer 1.1.0.
    fs::create_dir_all(ctx.cwd_path_join("publisher"))?;
    ctx.cd("publisher");
    std::fs::copy(&processor, ctx.cwd_path_join("processor.wasm"))?;
    pack_processor(&mut ctx, "1.0.0", "processor-1.0.0.tar").await;
    // Version 1.1.0 is a different binary, so that installing it changes the processor.
    std::fs::write(
        ctx.cwd_path_join("processor.wasm"),
        with_marker(&std::fs::read(&processor)?, b"1.1.0"),
    )?;
    pack_processor(&mut ctx, "1.1.0", "processor-1.1.0.tar").await;
    ctx.cd("..");

    // The installer uses the same 1.0.0 component for two installations on Counter.
    fs::create_dir_all(ctx.cwd_path_join("installer"))?;
    ctx.cd("installer");
    let installer = ctx.cwd_path_join(".");
    std::fs::copy(&counters, ctx.cwd_path_join("component.wasm"))?;
    fs::write_str(ctx.cwd_path_join("fixture-config.txt"), "processor fixture")?;
    std::fs::copy(
        ctx.cwd_path_join("../publisher/processor-1.0.0.tar"),
        ctx.cwd_path_join("processor.tar"),
    )?;
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            {environment}app: installer
            config:
              local:
                processor-settings:
                  batchLimit: 31
                  labels: [packaged, audit]
            components:
              it:agent-counters:
                componentWasm: component.wasm
            agents:
              PackageFileAgent:
                config:
                  file: ./fixture-config.txt
                  text: processor fixture
              Counter:
                plugins:
                  - installationName: {INSTALLATION}
                    component: {PROCESSOR_COMPONENT}
                    parameters:
                      callback-url: {callback_url}
                      secret-provider: null
                      settings: {{ $config: processor-settings }}
                  - installationName: second-audit
                    component: {PROCESSOR_COMPONENT}
                    parameters:
                      callback-url: {second_callback_url}
                      settings: {{ batchLimit: 7, labels: [independent] }}
        "#, environment = counters_environment(versions::sdk::MANIFEST), callback_url = callbacks.url,
        second_callback_url = second_callbacks.url},
    )?;
    assert!(
        ctx.cli(["install", "./processor.tar"])
            .await
            .success_or_dump()
    );
    assert!(ctx.cli([cmd::BUILD, flag::YES]).await.success_or_dump());

    let manifest_path = ctx.cwd_path_join("golem.yaml");
    let manifest = fs::read_to_string(&manifest_path)?;
    let invalid = manifest.replace("batchLimit: 31", "batchLimit: not-a-number");
    assert_ne!(invalid, manifest);
    fs::write_str(&manifest_path, invalid)?;
    let rejected = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    let output = format!("{}{}", rejected.stdout_text(), rejected.stderr_text());
    assert!(
        !rejected.success(),
        "deployment accepted invalid config: {output}"
    );
    assert!(
        output.contains("settings") && output.contains("declared config type"),
        "{output}"
    );
    fs::write_str(&manifest_path, manifest)?;
    assert!(ctx.cli([cmd::DEPLOY, flag::YES]).await.success_or_dump());

    // Two agents of the type, each with an `increment` before anything is toggled.
    let mut agent_ids = Vec::new();
    for name in ["toggled", "bystander"] {
        let key = format!(r#"Counter("{name}")"#);
        let created = json(&ctx, &[cmd::AGENT, cmd::CREATE, &key, "--keyed"]).await;
        let agent_id = created
            .iter()
            .find_map(|doc| doc["agentId"].as_str().map(str::to_owned))
            .expect("agent create reports the agent ID");
        assert!(
            ctx.cli([cmd::AGENT, cmd::INVOKE, &key, "increment"])
                .await
                .success_or_dump()
        );
        callbacks.wait_for_method(&agent_id, "increment").await;
        second_callbacks
            .wait_for_method(&agent_id, "increment")
            .await;
        for (callbacks, settings) in [
            (
                &callbacks,
                serde_json::json!({"batch_limit": 31, "labels": ["packaged", "audit"]}),
            ),
            (
                &second_callbacks,
                serde_json::json!({"batch_limit": 7, "labels": ["independent"]}),
            ),
        ] {
            let batches = callbacks.batches.lock().unwrap();
            for batch in batches
                .iter()
                .filter(|batch| batch.source_worker_id == agent_id)
            {
                assert!(batch.secret_probe.is_none());
                assert_eq!(batch.settings.as_ref(), Some(&settings));
            }
        }
        agent_ids.push((key, agent_id));
    }
    let (toggled_key, toggled_id) = agent_ids[0].clone();
    let (bystander_key, bystander_id) = agent_ids[1].clone();

    // The inactive interval: `count` runs while `audit` is deactivated for one agent only.
    let off = toggle(&ctx, "deactivate-processor", &toggled_key).await;
    assert_eq!(off["activated"], false);
    assert_eq!(off["processor"], INSTALLATION);
    for key in [&toggled_key, &bystander_key] {
        assert!(
            ctx.cli([cmd::AGENT, cmd::INVOKE, key, "count"])
                .await
                .success_or_dump()
        );
    }
    callbacks.wait_for_method(&bystander_id, "count").await;

    let on = toggle(&ctx, "activate-processor", &toggled_key).await;
    assert_eq!(on["activated"], true);
    for key in [&toggled_key, &bystander_key] {
        assert!(
            ctx.cli([cmd::AGENT, cmd::INVOKE, key, "component_version"])
                .await
                .success_or_dump()
        );
    }
    callbacks
        .wait_for_method(&toggled_id, "component-version")
        .await;
    callbacks
        .wait_for_method(&bystander_id, "component-version")
        .await;

    // Delivery is in order, so the later `component-version` shows that `count` is not late.
    let tail = |methods: Vec<String>| methods.into_iter().filter(|m| m != "agent-initialization");
    assert_eq!(
        tail(callbacks.methods_of(&toggled_id)).collect::<Vec<_>>(),
        ["increment", "component-version"],
        "the inactive interval is not backfilled"
    );
    assert_eq!(
        tail(callbacks.methods_of(&bystander_id)).collect::<Vec<_>>(),
        ["increment", "count", "component-version"],
        "the other agent keeps receiving"
    );

    // Pinning. A newer package that is only available changes nothing on build and redeploy.
    let pinned = lock_and_manifest(&installer);
    assert!(pinned.0.contains("1.0.0"), "{}", pinned.0);
    let installed = deployed_installation(&ctx).await;
    let installation = counter_installation(&ctx).await;
    std::fs::copy(
        ctx.cwd_path_join("../publisher/processor-1.1.0.tar"),
        ctx.cwd_path_join("processor-1.1.0.tar"),
    )?;
    assert!(ctx.cli([cmd::BUILD, flag::YES]).await.success_or_dump());
    assert!(ctx.cli([cmd::DEPLOY, flag::YES]).await.success_or_dump());
    assert_eq!(lock_and_manifest(&installer), pinned);
    assert_eq!(deployed_installation(&ctx).await, installed);
    assert_eq!(counter_installation(&ctx).await, installation);

    // A different package at the pinned path is not taken. A warm build keeps the pinned
    // package, which the digest-keyed cache holds, and a build with a cold cache refuses it.
    std::fs::copy(
        ctx.cwd_path_join("processor-1.1.0.tar"),
        ctx.cwd_path_join("processor.tar"),
    )?;
    assert!(ctx.cli([cmd::BUILD, flag::YES]).await.success_or_dump());
    assert!(ctx.cli([cmd::DEPLOY, flag::YES]).await.success_or_dump());
    assert_eq!(lock_and_manifest(&installer), pinned);
    assert_eq!(deployed_installation(&ctx).await, installed);

    let cold = tempfile::tempdir()?;
    for file in [
        "golem.yaml",
        "golem.lock",
        "processor.tar",
        "component.wasm",
        "fixture-config.txt",
    ] {
        std::fs::copy(installer.join(file), cold.path().join(file))?;
    }
    let refused = tokio::process::Command::new(&ctx.golem_cli_path)
        .arg("--config-dir")
        .arg(cold.path().join("config"))
        .args([cmd::BUILD, flag::YES])
        .current_dir(cold.path())
        .output()
        .await?;
    let refusal = format!(
        "{}{}",
        String::from_utf8_lossy(&refused.stdout),
        String::from_utf8_lossy(&refused.stderr)
    );
    assert!(
        !refused.status.success() && refusal.contains("digest"),
        "{refusal}"
    );

    // The explicit way to take the newer package is installing it. Only then the pin changes.
    std::fs::copy(
        ctx.cwd_path_join("../publisher/processor-1.0.0.tar"),
        ctx.cwd_path_join("processor.tar"),
    )?;
    assert!(
        ctx.cli(["install", "./processor-1.1.0.tar"])
            .await
            .success_or_dump()
    );
    let (lock, manifest) = lock_and_manifest(&installer);
    assert!(lock.contains("1.1.0") && !lock.contains("1.0.0"), "{lock}");
    assert!(manifest.contains("processor-1.1.0.tar"), "{manifest}");
    assert!(ctx.cli([cmd::BUILD, flag::YES]).await.success_or_dump());
    assert!(ctx.cli([cmd::DEPLOY, flag::YES]).await.success_or_dump());
    let updated = deployed_installation(&ctx).await;
    assert_eq!(installed["componentRevision"], 0);
    assert_eq!(
        updated["componentRevision"], 1,
        "the newer package deploys as a new revision of the processor component"
    );

    // The installation follows the new revision as a new installation: the processor worker of
    // the earlier revision is not reused for it.
    let repinned = counter_installation(&ctx).await;
    assert_eq!(installation["oplogProcessorComponentRevision"], 0);
    assert_eq!(repinned["oplogProcessorComponentRevision"], 1);
    assert_eq!(repinned["installationName"], INSTALLATION);
    assert_ne!(repinned["installationId"], installation["installationId"]);
    assert_ne!(repinned["pluginVersion"], installation["pluginVersion"]);

    // An agent that starts after the new revision is deployed is processed through it.
    let late = r#"Counter("late")"#;
    let created = json(&ctx, &[cmd::AGENT, cmd::CREATE, late, "--keyed"]).await;
    let late_id = created
        .iter()
        .find_map(|doc| doc["agentId"].as_str().map(str::to_owned))
        .expect("agent create reports the agent ID");
    assert!(
        ctx.cli([cmd::AGENT, cmd::INVOKE, late, "increment"])
            .await
            .success_or_dump()
    );
    callbacks.wait_for_method(&late_id, "increment").await;
    Ok(())
}

#[test]
#[timeout("20 minutes")]
async fn component_processors_installed_from_a_file_package_deliver_each_invocation()
-> anyhow::Result<()> {
    let processor = fixture("oplog_processor_release.wasm");
    let counters = fixture("it_agent_counters_release.wasm");

    let mut ctx = TestContext::new();
    ctx.start_server().await;
    let audit = Callbacks::start().await;
    let metrics = Callbacks::start().await;

    fs::create_dir_all(ctx.cwd_path_join("publisher"))?;
    ctx.cd("publisher");
    std::fs::copy(&processor, ctx.cwd_path_join("processor.wasm"))?;
    pack_processor(&mut ctx, "1.0.0", "processor.tar").await;
    ctx.cd("..");

    fs::create_dir_all(ctx.cwd_path_join("installer"))?;
    ctx.cd("installer");
    std::fs::copy(&counters, ctx.cwd_path_join("component.wasm"))?;
    fs::write_str(ctx.cwd_path_join("fixture-config.txt"), "processor fixture")?;
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            {environment}app: installer
            components:
              it:agent-counters:
                componentWasm: component.wasm
                plugins:
                  - installationName: audit
                    component: {PROCESSOR_COMPONENT}
                    parameters:
                      callback-url: {audit_url}
                  - installationName: metrics
                    component: {PROCESSOR_COMPONENT}
                    parameters:
                      callback-url: {metrics_url}
            agents:
              PackageFileAgent:
                config:
                  file: ./fixture-config.txt
                  text: processor fixture
        "#, environment = counters_environment(versions::sdk::MANIFEST), audit_url = audit.url, metrics_url = metrics.url},
    )?;
    assert!(
        ctx.cli(["install", "../publisher/processor.tar"])
            .await
            .success_or_dump()
    );
    assert!(ctx.cli([cmd::BUILD, flag::YES]).await.success_or_dump());
    assert!(ctx.cli([cmd::DEPLOY, flag::YES]).await.success_or_dump());

    let installations = [("audit", &audit), ("metrics", &metrics)];
    for (key, methods) in [
        (
            r#"Counter("component-installations")"#,
            &["increment", "count"][..],
        ),
        (r#"Repository("component-installations")"#, &["list"][..]),
    ] {
        let created = json(&ctx, &[cmd::AGENT, cmd::CREATE, key, "--keyed"]).await;
        let agent_id = created
            .iter()
            .find_map(|doc| doc["agentId"].as_str())
            .expect("agent create reports the agent ID");
        for &method in methods {
            assert!(
                ctx.cli([cmd::AGENT, cmd::INVOKE, key, method])
                    .await
                    .success_or_dump()
            );
            // Wait for delivery before the next invocation so the calls cannot share a batch.
            for (_, callbacks) in installations {
                callbacks.wait_for_method(agent_id, method).await;
            }
        }

        let (oplog, settled_index) = tokio::time::timeout(DELIVERY_TIMEOUT, async {
            loop {
                let oplog = json(&ctx, &[cmd::AGENT, "oplog", key]).await;
                if let Some(finished) = oplog.iter().rev().find(|doc| {
                    doc["entry"]["type"] == "AgentInvocationFinished"
                        && doc["entry"]["methodName"] == *methods.last().unwrap()
                }) && let Some(settled) = oplog.iter().find(|doc| {
                    doc["entry"]["type"] == "AgentInvocationSettled"
                        && doc["entry"]["invocationId"] == finished["entry"]["invocationId"]
                }) {
                    let index = settled["index"].as_u64().unwrap();
                    return (oplog, index);
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("final invocation of {key} did not settle"));

        let checkpoints = oplog
            .iter()
            .filter(|doc| doc["entry"]["type"] == "OplogProcessorCheckpoint")
            .map(|doc| {
                let PublicOplogEntry::OplogProcessorCheckpoint(checkpoint) =
                    serde_json::from_value(doc["entry"].clone()).unwrap()
                else {
                    unreachable!("filtered checkpoint entry")
                };
                (doc["index"].as_u64().unwrap(), checkpoint)
            })
            .collect::<BTreeMap<_, _>>();
        let mut targets = Vec::new();
        for (name, callbacks) in installations {
            let batches = tokio::time::timeout(DELIVERY_TIMEOUT, async {
                loop {
                    {
                        let received = callbacks.batches.lock().unwrap();
                        let batches = received.iter().filter(|batch| {
                            batch.source_worker_id == agent_id
                                && batch.rust_first_entry_index() <= settled_index
                        });
                        if batches.clone().any(|batch| {
                            batch.rust_first_entry_index() + batch.entry_count > settled_index
                        }) {
                            // The oplog snapshot already contains every index before these batches.
                            return batches.cloned().collect::<Vec<_>>();
                        }
                    }
                    callbacks.delivered.notified().await;
                }
            })
            .await
            .unwrap_or_else(|_| {
                panic!("{name} did not deliver settlement {settled_index} for {key}")
            });
            let expected = std::iter::once("agent-initialization")
                .chain(methods.iter().copied())
                .collect::<Vec<_>>();
            assert_eq!(
                Callbacks::methods(&batches),
                expected,
                "{name} delivery for {key}"
            );
            let mut end = 1;
            for batch in batches {
                let start = batch.rust_first_entry_index();
                // The executor need not forward a range that contains only checkpoints.
                assert!(
                    start >= end && checkpoints.range(end..start).count() as u64 == start - end,
                    "{name} batch for {key} starts at {start}; expected {end} or a checkpoint-only gap"
                );
                end = start + batch.entry_count;
            }
            let checkpoint = checkpoints
                .values()
                .find(|checkpoint| checkpoint.plugin.installation_name == name)
                .expect("installation checkpoint");
            assert_eq!(
                serde_json::from_str::<String>(&checkpoint.plugin.parameters["callback-url"])?,
                callbacks.url
            );
            targets.push(checkpoint.target_agent_id);
        }
        assert_ne!(
            targets[0], targets[1],
            "the named installations must use different processor agents"
        );
    }
    Ok(())
}

#[test]
#[timeout("20 minutes")]
async fn processor_component_that_changes_only_its_environment_re_pins_its_consumers()
-> anyhow::Result<()> {
    let processor = fixture("oplog_processor_release.wasm");
    let counters = fixture("it_agent_counters_release.wasm");

    let mut ctx = TestContext::new();
    ctx.start_server().await;
    let callbacks = Callbacks::start().await;

    std::fs::copy(&processor, ctx.cwd_path_join("processor.wasm"))?;
    std::fs::copy(&counters, ctx.cwd_path_join("component.wasm"))?;
    fs::write_str(ctx.cwd_path_join("fixture-config.txt"), "processor fixture")?;
    let write_manifest = |ctx: &TestContext, marker: &str| {
        fs::write_str(
            ctx.cwd_path_join("golem.yaml"),
            formatdoc! {r#"
                {environment}app: installer
                components:
                  {PROCESSOR_COMPONENT}:
                    componentWasm: processor.wasm
                    env:
                      AUDIT_MARKER: {marker}
                  it:agent-counters:
                    componentWasm: component.wasm
                agents:
                  PackageFileAgent:
                    config:
                      file: ./fixture-config.txt
                      text: processor fixture
                  Counter:
                    plugins:
                      - installationName: {INSTALLATION}
                        component: {PROCESSOR_COMPONENT}
                        parameters:
                          callback-url: {callback_url}
            "#, environment = counters_environment(versions::sdk::MANIFEST), callback_url = callbacks.url},
        )
    };

    write_manifest(&ctx, "first")?;
    assert!(ctx.cli([cmd::BUILD, flag::YES]).await.success_or_dump());
    assert!(ctx.cli([cmd::DEPLOY, flag::YES]).await.success_or_dump());
    let processor_before = deployed_installation(&ctx).await;
    let installation_before = counter_installation(&ctx).await;
    let consumer_before = consumer_revision(&ctx).await;
    assert_eq!(processor_before["componentRevision"], 0);
    assert_eq!(installation_before["oplogProcessorComponentRevision"], 0);

    // The control: a redeploy of the same manifest changes neither the processor component, nor
    // the installation, nor the revision of the consumer.
    assert!(ctx.cli([cmd::BUILD, flag::YES]).await.success_or_dump());
    assert!(ctx.cli([cmd::DEPLOY, flag::YES]).await.success_or_dump());
    assert_eq!(deployed_installation(&ctx).await, processor_before);
    assert_eq!(counter_installation(&ctx).await, installation_before);
    assert_eq!(consumer_revision(&ctx).await, consumer_before);

    // Only the environment of the processor component changes. Its Wasm is the same file.
    write_manifest(&ctx, "second")?;
    assert!(ctx.cli([cmd::BUILD, flag::YES]).await.success_or_dump());
    assert!(ctx.cli([cmd::DEPLOY, flag::YES]).await.success_or_dump());
    let processor_after = deployed_installation(&ctx).await;
    assert!(processor_before["componentSize"].is_u64());
    assert_eq!(
        processor_after["componentSize"], processor_before["componentSize"],
        "the Wasm of the processor component is the same file"
    );
    assert_eq!(processor_after["componentRevision"], 1);

    let installation_after = counter_installation(&ctx).await;
    assert_eq!(installation_after["oplogProcessorComponentRevision"], 1);
    assert_ne!(
        installation_after["installationId"], installation_before["installationId"],
        "the new revision of the processor gets a new installation"
    );
    assert_ne!(
        installation_after["pluginVersion"],
        installation_before["pluginVersion"]
    );
    let consumer_after = consumer_revision(&ctx).await;
    assert_eq!(
        consumer_after,
        consumer_before + 1,
        "the consumer is a new revision that pins the new installation"
    );

    // A redeploy of the changed manifest is the control again.
    assert!(ctx.cli([cmd::BUILD, flag::YES]).await.success_or_dump());
    assert!(ctx.cli([cmd::DEPLOY, flag::YES]).await.success_or_dump());
    assert_eq!(deployed_installation(&ctx).await, processor_after);
    assert_eq!(counter_installation(&ctx).await, installation_after);
    assert_eq!(consumer_revision(&ctx).await, consumer_after);
    Ok(())
}

#[test]
#[timeout("20 minutes")]
async fn package_pack_refuses_a_processor_installation_without_a_source() -> anyhow::Result<()> {
    let counters = fixture("it_agent_counters_release.wasm");

    let mut ctx = TestContext::new();
    ctx.start_server().await;

    std::fs::copy(&counters, ctx.cwd_path_join("component.wasm"))?;
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            {environment}app: audit-publisher
            package: {{ name: audit-publisher, version: 1.0.0, calls: [Counter] }}
            components:
              it:agent-counters:
                componentWasm: component.wasm
            agents:
              Counter:
                plugins:
                  - installationName: {INSTALLATION}
        "#, environment = counters_environment(versions::sdk::MANIFEST)},
    )?;

    let packed = ctx
        .cli(["package", "pack", "--output", "publisher.tar"])
        .await;
    assert!(!packed.success(), "pack must refuse the installation");
    let output = format!("{}{}", packed.stdout_text(), packed.stderr_text());
    assert!(output.contains("must set either"), "{output}");
    assert!(
        !ctx.cwd_path_join("publisher.tar").exists(),
        "no package is written"
    );
    Ok(())
}
