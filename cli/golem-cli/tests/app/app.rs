use crate::app::{
    CLOSED_OUTPUT_EXIT, ClosedStream, TestContext, cmd, copy_placeholder_wasm,
    extracted_component_metadata_path_hash, extracted_metadata_json, flag, pattern,
    placeholder_component_wasm, seed_empty_component, seed_extracted_metadata,
    seed_extraction_marker, seed_full_extracted_metadata,
};
use crate::{Tracing, workspace_path};

use golem_cli::fs;
use golem_cli::model::language::GuestLanguage;
use golem_cli::sdk_overrides::sdk_overrides;
use golem_cli::versions;
use golem_common::model::agent::ExtractedComponentMetadata;
use golem_common::schema::SchemaType;
use golem_common::schema::graph::SchemaGraph;
use golem_common::schema::tool::{
    CommandBody, CommandTree, Doc, Formatter, Globals, Positional, Positionals,
    ResultSpec as ToolResultSpec, Tool,
};
use indoc::{formatdoc, indoc};
use serde_json::Value as JsonValue;
use std::path::Path;
use std::time::Duration;
use strum::IntoEnumIterator;
use test_r::{inherit_test_dep, test, timeout};
use toml_edit::{DocumentMut, value};

inherit_test_dep!(Tracing);

#[test]
fn tracing_can_be_initialized_again(_tracing: &Tracing) {
    Tracing::init();
}

#[test]
async fn cli_binary_version_matches_metadata_cache_version(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let output = ctx.cli(["--version"]).await;
    assert!(output.success_or_dump());
    assert_eq!(
        output.stdout_text().trim(),
        format!("golem {}", golem_cli::version())
    );
}

#[test]
#[timeout("15m")]
async fn quickjs_generated_wrapper_builds_with_websocket(_tracing: &Tracing) {
    let ctx = TestContext::new();
    fs::create_dir_all(ctx.cwd_path_join("wit")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("wit/main.wit"),
        "package test:websocket; world websocket-probe { export run: func() -> string; }",
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("probe.js"),
        r#"export function run() { return typeof WebSocket; }"#,
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}
            app: websocket-wrapper
            environments:
              local:
                server: local
            components:
              test:websocket:
                dir: .
                componentWasm: wrapper/target/wasm32-wasip2/release/websocket_probe.wasm
                build:
                  - generateQuickjsCrate: wrapper
                    wit: wit
                    jsModules:
                      main: probe.js
                  - command: cargo build --manifest-path wrapper/Cargo.toml --target-dir wrapper/target --target wasm32-wasip2 --release --no-default-features --features p3,websocket
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let output = ctx.cli(["build", "--step", "build"]).await;
    assert!(output.success_or_dump());
}

#[test]
#[timeout("2m")]
async fn local_server_lease_renewals_without_otlp_do_not_warn(_tracing: &Tracing) {
    let mut ctx = TestContext::new();
    let server_log = ctx.cwd_path_join("lease-renewals-server.log");
    ctx.server_log = Some(server_log.clone());
    ctx.add_env_var(
        "RUST_LOG",
        "info,golem_shard_manager::sharding::shard_management=debug",
    );
    ctx.start_server().await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(75);
    loop {
        let logs = fs::read_to_string(&server_log).unwrap();
        assert!(
            !logs.contains("can not set parent trace_id to span"),
            "{logs}"
        );
        assert!(!logs.contains("LayerNotFound"), "{logs}");
        if logs.matches("Renewing shard lease").count() >= 3 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "did not observe three lease renewals: {logs}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn write_extracted_agent_types(
    path: impl AsRef<Path>,
    json: impl AsRef<str>,
) -> anyhow::Result<()> {
    fs::write_str(path, extracted_metadata_json(json.as_ref()))
}

#[test]
async fn static_config_inspection_resolves_selected_owner_and_provenance(_tracing: &Tracing) {
    use golem_common::model::agent::{AgentConfigSource, AgentTypeName};
    use golem_common::schema::agent::AgentConfigDeclarationSchema;
    use golem_common::schema::{AgentTypeSchema, NamedFieldType};

    let mut ctx = TestContext::new();
    ctx.cd(ctx.cwd_path().canonicalize().unwrap());
    ctx.add_env_var("STATIC_CONFIG_TEST_LABEL", "from-environment");
    let wasm = ctx.cwd_path_join("main.wasm");
    copy_placeholder_wasm(placeholder_component_wasm(&ctx), &wasm);
    let mut agents: Vec<AgentTypeSchema> = serde_json::from_str(
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    )
    .unwrap();
    agents.retain(|agent| agent.type_name.0 == "BarAgent");
    agents[0].config = vec![AgentConfigDeclarationSchema {
        source: AgentConfigSource::Local,
        path: vec!["settings".into()],
        value_type: SchemaType::record(vec![
            NamedFieldType {
                name: "label".into(),
                body: SchemaType::string(),
                metadata: Default::default(),
            },
            NamedFieldType {
                name: "count".into(),
                body: SchemaType::u32(),
                metadata: Default::default(),
            },
            NamedFieldType {
                name: "literal".into(),
                body: SchemaType::string(),
                metadata: Default::default(),
            },
        ]),
        default_value: Some(golem_common::schema::SchemaValue::Record {
            fields: vec![
                golem_common::schema::SchemaValue::String("code".into()),
                golem_common::schema::SchemaValue::U32(31),
                golem_common::schema::SchemaValue::String("{{ not_a_template }}".into()),
            ],
        }),
    }];
    agents[0].config.push(AgentConfigDeclarationSchema {
        source: AgentConfigSource::Local,
        path: vec!["global".into()],
        value_type: SchemaType::bool(),
        default_value: None,
    });
    let mut incomplete = agents[0].clone();
    incomplete.type_name = AgentTypeName("Incomplete".into());
    incomplete.config[0].default_value = None;
    agents.push(incomplete);
    seed_extracted_metadata(
        &ctx,
        "app:main",
        &wasm,
        &serde_json::to_string(&agents).unwrap(),
    );
    seed_extraction_marker(&ctx, "app:main");
    fs::write_str(
        ctx.cwd_path_join("schema.yaml"),
        formatdoc! {r#"
        manifestVersion: {version}
        componentTemplates:
          with-config:
            config:
              global: true
        "#, version = versions::sdk::MANIFEST},
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
        manifestVersion: {version}
        app: static-inspection
        includes: [schema.yaml]
        environments:
          local:
            server: local
        config:
          local:
            label: "{{{{ STATIC_CONFIG_TEST_LABEL }}}}"
            defaults: {{ global: true, otherAgentField: false }}
        components:
          app:main:
            templates: with-config
            componentWasm: main.wasm
        agents:
          BarAgent:
            config:
              settings:
                label: {{ $config: label }}
                count: 0
    "#, version = versions::sdk::MANIFEST},
    )
    .unwrap();
    let result = ctx
        .cli([
            "config",
            "get",
            "BarAgent.settings",
            "--show-secrets",
            "--format",
            "json",
        ])
        .await;
    assert!(result.success_or_dump());
    let documents: Vec<JsonValue> = result.stdout_json();
    let field = &documents[0]["field"];
    assert_eq!(documents[0]["$type"], "config.get");
    assert_eq!(
        field["fill"],
        serde_json::json!({"label":"from-environment","count":0,"literal":"{{ not_a_template }}"})
    );
    assert!(
        field["sources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|source| source["origin"]["path"]
                == serde_json::json!(["config", "local", "label"]))
    );

    let list = ctx
        .cli([
            "config",
            "list",
            "--agent-type",
            "BarAgent",
            "--show-secrets",
            "--format",
            "json",
        ])
        .await;
    assert!(list.success_or_dump());
    let documents: Vec<JsonValue> = list.stdout_json();
    let fields = documents[0]["fields"].as_array().unwrap();
    assert_eq!(fields.len(), 2);
    assert!(fields.contains(field));
    let component = ctx
        .cli([
            "config",
            "get",
            "BarAgent.global",
            "--component",
            "app:main",
            "--show-secrets",
            "--format",
            "json",
        ])
        .await;
    assert!(component.success_or_dump());
    let documents: Vec<JsonValue> = component.stdout_json();
    assert_eq!(documents[0]["field"]["fill"], true);
    assert_eq!(documents[0]["field"]["agentType"], "BarAgent");
    assert!(
        documents[0]["field"]["sources"][0]["origin"]["file"]
            .as_str()
            .unwrap()
            .ends_with("schema.yaml")
    );
    assert_eq!(
        documents[0]["field"]["sources"][0]["origin"]["path"],
        serde_json::json!(["componentTemplates", "with-config", "config", "global"])
    );
    for format in ["text", "json", "yaml"] {
        for command in [
            vec!["config", "get", "BarAgent.settings"],
            vec!["config", "list", "--agent-type", "BarAgent"],
        ] {
            let mut args = command;
            args.extend(["--format", format]);
            let masked = ctx.cli(&args).await;
            assert!(masked.success_or_dump());
            let output = format!("{}{}", masked.stdout_text(), masked.stderr_text());
            assert!(!output.contains("from-environment"), "{output}");
            assert!(output.contains("***"), "{output}");
            assert!(output.contains("settings"), "{output}");
            if format == "json" {
                let documents: Vec<JsonValue> = masked.stdout_json();
                let masked_field = documents[0].get("field").unwrap_or_else(|| {
                    documents[0]["fields"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|field| field["path"] == serde_json::json!(["settings"]))
                        .unwrap()
                });
                assert_eq!(
                    masked_field["fill"],
                    serde_json::json!({"label":"***", "count":"***", "literal":"***"})
                );
                assert_eq!(masked_field["sources"], field["sources"]);
            }
            args.push("--show-secrets");
            let revealed = ctx.cli(&args).await;
            assert!(revealed.success_or_dump());
            assert!(
                format!("{}{}", revealed.stdout_text(), revealed.stderr_text())
                    .contains("from-environment")
            );
        }
    }
    let all = ctx.cli(["config", "list"]).await;
    assert!(!all.success());
    assert!(all.stderr_contains("Incomplete"));
    let wrong_case = ctx.cli(["config", "get", "BarAgent.Settings"]).await;
    assert!(!wrong_case.success());
    assert!(wrong_case.stderr_contains("No static config declaration"));

    let inputs = ctx
        .cli([
            "component",
            "manifest-trace",
            "--show-secrets",
            "-F",
            "json",
        ])
        .await;
    assert!(inputs.success_or_dump());
    let input_documents: Vec<JsonValue> = inputs.stdout_json();
    assert!(input_documents[0]["resolvedConfig"].is_null());
    assert_eq!(input_documents[0]["manifestOnly"], true);
    assert!(input_documents[0].get("agents").is_none());
    assert_eq!(
        input_documents[0]["properties"]["config"]["value"],
        serde_json::json!({"global": true})
    );

    let invalid = ctx.cli(["component", "manifest-trace", "--build"]).await;
    assert!(!invalid.success());
    assert!(invalid.stderr_contains("Incomplete"));

    agents.retain(|agent| agent.type_name.0 == "BarAgent");
    seed_extracted_metadata(
        &ctx,
        "app:main",
        &wasm,
        &serde_json::to_string(&agents).unwrap(),
    );
    let resolved = ctx
        .cli([
            "component",
            "manifest-trace",
            "--build",
            "--show-secrets",
            "-F",
            "json",
        ])
        .await;
    assert!(resolved.success_or_dump());
    let documents: Vec<JsonValue> = resolved.stdout_json();
    assert_eq!(documents[0]["manifestOnly"], false);
    assert_eq!(documents[0]["properties"], input_documents[0]["properties"]);
    let fields = documents[0]["resolvedConfig"].as_array().unwrap();
    assert_eq!(fields.len(), 2);
    assert_eq!(
        fields
            .iter()
            .find(|f| f["path"] == serde_json::json!(["settings"]))
            .unwrap(),
        field
    );
    assert_eq!(
        fields
            .iter()
            .find(|f| f["path"] == serde_json::json!(["global"]))
            .unwrap()["fill"],
        true
    );
    assert!(fields.iter().all(|field| field["agentType"] == "BarAgent"));

    let manifest = ctx.cwd_path_join("golem.yaml");
    let valid_manifest = fs::read_to_string(&manifest).unwrap();
    fs::write_str(
        &manifest,
        valid_manifest.replace("count: 0", "count: 0\n      typo: false"),
    )
    .unwrap();
    let typo = ctx.cli(["config", "get", "BarAgent.settings"]).await;
    assert!(!typo.success());
    assert!(typo.stderr_contains("unknown config field"));
    fs::write_str(&manifest, &valid_manifest).unwrap();
    for format in ["text", "json", "yaml"] {
        let masked = ctx
            .cli(["component", "manifest-trace", "--build", "--format", format])
            .await;
        assert!(masked.success_or_dump());
        let output = format!("{}{}", masked.stdout_text(), masked.stderr_text());
        assert!(!output.contains("from-environment"), "{output}");
        assert!(output.contains("***"), "{output}");
    }
    let template = ctx.cwd_path_join("schema.yaml");
    let original_template = fs::read_to_string(&template).unwrap();
    fs::write_str(
        &template,
        original_template.replace("global: true", "$config: defaults"),
    )
    .unwrap();
    fs::write_str(
        &manifest,
        valid_manifest.replace("count: 0", "count: 0\n        literal: complete-value"),
    )
    .unwrap();
    let selected = ctx
        .cli([
            "config",
            "get",
            "BarAgent.global",
            "--show-secrets",
            "--format",
            "json",
        ])
        .await;
    assert!(selected.success_or_dump());
    let selected_documents: Vec<JsonValue> = selected.stdout_json();
    assert_eq!(selected_documents[0]["field"]["fill"], true);
    assert_eq!(
        selected_documents[0]["field"]["sources"][0]["origin"]["path"],
        serde_json::json!(["config", "local", "defaults", "global"])
    );
    fs::write_str(&template, original_template).unwrap();
    fs::write_str(&manifest, &valid_manifest).unwrap();
    fs::write_str(
        &manifest,
        fs::read_to_string(&manifest).unwrap().replace(
            "    componentWasm: main.wasm",
            "    componentWasm: main.wasm\n  app:second:\n    componentWasm: main.wasm",
        ),
    )
    .unwrap();
    let mut incomplete = agents[0].clone();
    incomplete.type_name = AgentTypeName("Incomplete".into());
    incomplete.config[0].default_value = None;
    seed_extracted_metadata(
        &ctx,
        "app:second",
        &wasm,
        &serde_json::to_string(&vec![incomplete]).unwrap(),
    );
    seed_extraction_marker(&ctx, "app:second");
    let partial = ctx
        .cli([
            "component",
            "manifest-trace",
            "--build",
            "--show-secrets",
            "-F",
            "json",
        ])
        .await;
    assert!(!partial.success());
    assert!(partial.stderr_contains("Incomplete"));
    let partial_documents: Vec<JsonValue> = partial.stdout_json();
    assert_eq!(partial_documents, documents);

    std::fs::write(&wasm, b"invalid stale Wasm").unwrap();
    let stale = ctx.cli(["component", "manifest-trace", "-F", "json"]).await;
    assert!(stale.success_or_dump());
    for document in stale.stdout_json::<JsonValue>() {
        assert_eq!(document["manifestOnly"], true);
        assert!(document.get("agents").is_none());
        assert!(document["resolvedConfig"].is_null());
    }

    std::fs::remove_file(wasm).unwrap();
    let inputs = ctx.cli(["component", "manifest-trace"]).await;
    assert!(inputs.success_or_dump());
    let missing = ctx.cli(["component", "manifest-trace", "--build"]).await;
    assert!(!missing.success());
    assert!(missing.stderr_contains("main.wasm"));
    assert!(!missing.stderr_contains("run `golem build` or pass --build"));
}

#[test]
#[test_r::tag(deploy)]
#[test_r::tag(deploy_runtime)]
#[timeout("10 minutes")]
async fn static_config_catalog_changes_apply_on_deploy_and_agent_update(_tracing: &Tracing) {
    use golem_cli::model::invoke_result_view::InvokeResultView;
    use golem_common::schema::FromSchema;

    async fn read(ctx: &TestContext, id: &str) -> String {
        let output = ctx
            .cli([
                "agent",
                "invoke",
                id,
                "read",
                "--no-stream",
                "--format",
                "json",
            ])
            .await;
        assert!(output.success_or_dump());
        let documents: Vec<InvokeResultView> = output.stdout_json();
        String::from_value(documents[0].result_json.as_ref().unwrap().value()).unwrap()
    }

    let mut ctx = TestContext::new();
    ctx.add_env_var("CARGO_BUILD_JOBS", "2");
    assert!(
        ctx.cli(["new", "static-config", "--template", "rust", "--yes"])
            .await
            .success_or_dump()
    );
    ctx.cd("static-config");
    let lib = walkdir::WalkDir::new(ctx.cwd_path())
        .into_iter()
        .filter_map(Result::ok)
        .map(|entry| entry.into_path())
        .find(|path| path.ends_with("src/lib.rs"))
        .unwrap();
    let original = fs::read_to_string(&lib).unwrap();
    fs::write_str(&lib, format!("{original}\n{}", indoc! {r#"
        use golem_rust::agentic::Config;
        use golem_rust::{agent_definition, agent_implementation, ConfigSchema};

        #[derive(ConfigSchema)]
        pub struct StaticConfig {
            pub label: String,
            pub count: u32,
            pub optional: Option<String>,
        }

        #[agent_definition(serial = true)]
        pub trait StaticConfigAgent {
            fn new(name: String, #[agent_config] config: Config<StaticConfig>) -> Self;
            fn read(&self) -> String;
        }
        struct StaticConfigAgentImpl { config: Config<StaticConfig> }
        #[agent_implementation]
        impl StaticConfigAgent for StaticConfigAgentImpl {
            fn new(_name: String, #[agent_config] config: Config<StaticConfig>) -> Self { Self { config } }
            fn read(&self) -> String {
                let config = self.config.get().unwrap();
                format!("{}:{}:{:?}", config.label, config.count, config.optional)
            }
        }
    "#})).unwrap();
    let manifest = ctx.cwd_path_join("golem.yaml");
    let original = fs::read_to_string(&manifest).unwrap();
    let manifest_with_catalog = format!(
        "{original}\n{}",
        indoc! {r#"
        config:
          local:
            label: first
        agents:
          StaticConfigAgent:
            config:
              label: { $config: label }
              count: 0
    "#}
    );
    fs::write_str(&manifest, &manifest_with_catalog).unwrap();
    ctx.start_server().await;
    assert!(ctx.cli(["deploy", "--yes"]).await.success_or_dump());
    let old = r#"StaticConfigAgent("old")"#;
    let overridden = r#"StaticConfigAgent("override")"#;
    assert_eq!(read(&ctx, old).await, "first:0:None");
    assert!(
        ctx.cli([
            "agent",
            "create",
            overridden,
            "--keyed",
            "--config",
            r#"label="creation""#
        ])
        .await
        .success_or_dump()
    );
    assert_eq!(read(&ctx, overridden).await, "creation:0:None");

    fs::write_str(
        &manifest,
        manifest_with_catalog.replace("label: first", "label: second"),
    )
    .unwrap();
    let plan = ctx
        .cli(["deploy", "--plan", "--show-secrets", "--format", "json"])
        .await;
    assert!(plan.success_or_dump());
    let documents: Vec<JsonValue> = plan.stdout_json();
    let deployment_diff = &documents
        .iter()
        .find(|document| document["$type"] == "deploy.plan")
        .unwrap()["deploymentDiff"];
    let components = deployment_diff["components"].as_object().unwrap();
    assert_eq!(components.len(), 1);
    let agent_changes = components.values().next().unwrap()["agentTypeProvisionConfigChanges"]
        .as_object()
        .unwrap();
    assert_eq!(agent_changes.len(), 1);
    assert_eq!(
        agent_changes["StaticConfigAgent"]["configChanges"],
        serde_json::json!({"label": "second"})
    );
    assert!(
        documents
            .iter()
            .all(|document| document.get("staticConfig").is_none())
    );
    assert!(ctx.cli(["deploy", "--yes"]).await.success_or_dump());
    assert_eq!(
        read(&ctx, r#"StaticConfigAgent("new")"#).await,
        "second:0:None"
    );
    assert_eq!(read(&ctx, old).await, "first:0:None");
    for id in [old, overridden] {
        assert!(
            ctx.cli(["agent", "update", id, "--await", "--yes"])
                .await
                .success_or_dump()
        );
    }
    assert_eq!(read(&ctx, old).await, "second:0:None");
    assert_eq!(read(&ctx, overridden).await, "creation:0:None");
}

#[test]
async fn app_help_in_empty_folder(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let outputs = ctx.cli(cmd::NO_ARGS).await;
    assert!(!outputs.success());
    assert!(outputs.stderr_contains(pattern::HELP_USAGE));
    assert!(!outputs.stderr_contains(pattern::HELP_APPLICATION_COMPONENTS));
    assert!(!outputs.stderr_contains(pattern::HELP_APPLICATION_CUSTOM_COMMANDS));
}

#[test]
#[timeout("2m")]
async fn local_server_exports_tokio_runtime_metrics_once(_tracing: &Tracing) {
    let mut ctx = TestContext::new();
    let server_log = ctx.cwd_path_join("runtime-metrics-server.log");
    ctx.server_log = Some(server_log.clone());
    ctx.add_env_var("RUST_LOG", "info");
    ctx.start_server().await;

    let metrics_url = format!("http://localhost:{}/metrics", ctx.router_port());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let metrics = reqwest::get(&metrics_url)
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
        if metrics.lines().any(|line| {
            line.strip_prefix("golem_tokio_workers_count ")
                .and_then(|value| value.parse::<f64>().ok())
                .is_some_and(|value| value > 0.0)
        }) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "local server metrics did not contain golem_tokio_workers_count"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    assert!(
        !fs::read_to_string(server_log)
            .unwrap()
            .contains("Failed to install tokio runtime metrics recorder")
    );
}

enum Closed {
    Stdout,
    Stderr,
}

async fn exit_code_with_closed(
    ctx: &TestContext,
    closed: Closed,
    args: &[&str],
) -> (Option<i32>, String) {
    let outputs = match closed {
        Closed::Stdout => ctx.cli_with_broken_stdout(args.iter().copied()).await,
        Closed::Stderr => ctx.cli_with_broken_stderr(args.iter().copied()).await,
    };
    (outputs.exit_code(), outputs.stderr_text())
}

async fn assert_the_server_keeps_running_without_a_reader(closed: ClosedStream) {
    let mut ctx = TestContext::new();
    ctx.server_closed_stream = Some(closed);
    ctx.start_server().await;

    tokio::time::sleep(Duration::from_secs(5)).await;
    let server = ctx.server_process.as_mut().unwrap();
    assert!(
        server.try_wait().unwrap().is_none(),
        "the server ended after the reader of one of its outputs had gone"
    );
}

/// Runs a shell pipeline in a pseudo-terminal that is in canonical mode with echo, and asserts
/// that its first command ends with the exit code of SIGPIPE and that `stty -a` shows a terminal
/// in canonical mode with echo afterwards. When `wait_for` is given, the file is created once
/// the text has appeared on the terminal.
#[cfg(unix)]
mod terminal_tests {
    use super::*;
    use test_r::test;

    async fn assert_terminal_is_usable_after_closed_stdout(
        ctx: &TestContext,
        pipeline: String,
        wait_for: Option<(&'static str, std::path::PathBuf)>,
    ) {
        let working_dir = ctx.working_dir.clone();
        let (exit, output) = tokio::task::spawn_blocking(move || {
            let script =
                format!("stty icanon echo; {pipeline}; echo \"EXIT=${{PIPESTATUS[0]}}\"; stty -a");
            let mut command = std::process::Command::new("bash");
            command
                .current_dir(working_dir)
                .env("TERM", "xterm-256color")
                .args(["-c", &script]);
            use expectrl::Expect;
            let mut session = expectrl::Session::spawn(command).expect("failed to spawn bash");
            session.set_expect_timeout(Some(Duration::from_secs(60)));
            if let Some((text, file)) = wait_for {
                session
                    .expect(text)
                    .unwrap_or_else(|error| panic!("'{text}' did not appear: {error}"));
                std::fs::write(file, "").unwrap();
            }
            let exit = session
                .expect(expectrl::Regex("EXIT=[0-9]+"))
                .expect("the CLI did not end")
                .as_bytes()
                .to_vec();
            let rest = session.expect(expectrl::Eof).expect("no end of output");
            (
                String::from_utf8_lossy(&exit).to_string(),
                String::from_utf8_lossy(rest.as_bytes()).to_string(),
            )
        })
        .await
        .unwrap();

        println!("{exit}\n{output}");
        assert!(exit.ends_with("EXIT=141"), "{exit}");
        let flags: Vec<&str> = output.split_whitespace().collect();
        assert!(
            flags.contains(&"icanon"),
            "the terminal is not in canonical mode after the CLI ended"
        );
        assert!(
            flags.contains(&"echo"),
            "the terminal does not echo after the CLI ended"
        );
    }

    /// The CLI waits at an interactive prompt, with the terminal in raw mode, when the reader of its
    /// stdout leaves.
    #[test]
    #[timeout("2m")]
    async fn the_terminal_settings_come_back_when_the_reader_of_stdout_leaves_during_a_prompt(
        _tracing: &Tracing,
    ) {
        let ctx = TestContext::new();
        let golem_cli = ctx.golem_cli_path.display();
        let config_dir = ctx.config_dir.path().display();
        let leave = ctx.cwd_path_join("reader-leaves");

        // The reader of stdout stays until the prompt has appeared.
        let pipeline = format!(
            "'{golem_cli}' --config-dir '{config_dir}' profile new \
         | {{ while [ ! -e '{leave}' ]; do sleep 0.2; done; }}",
            leave = leave.display()
        );
        assert_terminal_is_usable_after_closed_stdout(
            &ctx,
            pipeline,
            Some(("create a new profile interactively", leave)),
        )
        .await;
    }

    /// The reader of stdout takes the terminal before the CLI starts, as a pager does: it sets raw
    /// mode, and it puts the terminal back before it leaves. The CLI opens no prompt, so the terminal
    /// must stay as the reader left it.
    #[test]
    #[timeout("2m")]
    async fn the_terminal_settings_stay_as_the_reader_of_stdout_left_them(_tracing: &Tracing) {
        let ctx = TestContext::new();
        let golem_cli = ctx.golem_cli_path.display();
        let config_dir = ctx.config_dir.path().display();
        let raw_mode_set = ctx.cwd_path_join("raw-mode-set");

        // The CLI starts once the terminal is in raw mode. The reader takes the first byte of the
        // output, so the CLI runs when the reader puts the terminal back and leaves. The rest of the
        // output does not fit into the pipe, so the CLI ends at a failed write.
        let pipeline = format!(
            "{{ while [ ! -e '{raw_mode_set}' ]; do sleep 0.1; done; \
            '{golem_cli}' --config-dir '{config_dir}' completion bash; }} \
         | {{ stty raw -echo < /dev/tty; touch '{raw_mode_set}'; head -c 1 > /dev/null; \
              stty sane < /dev/tty; }}",
            raw_mode_set = raw_mode_set.display()
        );
        assert_terminal_is_usable_after_closed_stdout(&ctx, pipeline, None).await;
    }
}

#[test]
#[timeout("2m")]
async fn the_server_keeps_running_when_the_reader_of_its_stdout_has_gone(_tracing: &Tracing) {
    assert_the_server_keeps_running_without_a_reader(ClosedStream::Stdout).await;
}

#[test]
#[timeout("2m")]
async fn the_server_keeps_running_when_the_reader_of_its_stderr_has_gone(_tracing: &Tracing) {
    assert_the_server_keeps_running_without_a_reader(ClosedStream::Stderr).await;
}

#[test]
async fn a_verbose_command_ends_with_the_exit_code_of_sigpipe_when_the_reader_of_stderr_has_gone(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    // The command writes only to stdout, but its diagnostics go to stderr.
    let (code, stderr) =
        exit_code_with_closed(&ctx, Closed::Stderr, &["-vvv", cmd::COMPLETION, "bash"]).await;
    assert_eq!(code, Some(CLOSED_OUTPUT_EXIT), "{stderr}");
}

#[test]
async fn a_command_whose_stdout_has_no_reader_ends_with_the_exit_code_of_sigpipe(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();

    // The reader is gone before the command starts: the watch or the first write to stdout ends it.
    // `build` prints its failure line, and `new` its missing input, to stdout in text format.
    for args in [
        &[cmd::BUILD][..],
        &[flag::YES, cmd::NEW][..],
        &["--help"][..],
        &[cmd::COMPLETION, "bash"][..],
    ] {
        let (code, stderr) = exit_code_with_closed(&ctx, Closed::Stdout, args).await;
        assert_eq!(
            code,
            Some(CLOSED_OUTPUT_EXIT),
            "{args:?} with a closed stdout: {stderr}"
        );
        assert!(!stderr.contains("panicked"));
        assert!(!stderr.contains("Broken pipe"));
    }
}

#[test]
async fn a_command_that_writes_to_a_closed_stderr_ends_with_the_exit_code_of_sigpipe(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();

    // `build` prints the hint about the missing manifest to stderr.
    for args in [
        &["--no-such-flag", cmd::NEW][..],
        &[flag::YES, cmd::NEW][..],
        &[cmd::BUILD][..],
    ] {
        let (code, _) = exit_code_with_closed(&ctx, Closed::Stderr, args).await;
        assert_eq!(
            code,
            Some(CLOSED_OUTPUT_EXIT),
            "{args:?} with a closed stderr"
        );
    }
}

#[test]
async fn a_command_that_does_not_write_to_the_closed_stream_keeps_its_own_exit_code(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();

    // A usage error of clap goes to stderr only, and a command line that does not parse starts no
    // watch of stdout.
    let (code, _) =
        exit_code_with_closed(&ctx, Closed::Stdout, &["--no-such-flag", cmd::NEW]).await;
    assert_eq!(code, Some(2), "a usage error with a closed stdout");

    // The completion script goes to stdout only.
    let (code, _) = exit_code_with_closed(&ctx, Closed::Stderr, &[cmd::COMPLETION, "bash"]).await;
    assert_eq!(code, Some(0), "completion with a closed stderr");
}

/// Missing `app new` input in non-interactive mode is a usage error: like clap, the error and the
/// command help go to stderr with exit code 2.
#[test]
async fn app_new_without_input_in_non_interactive_mode_shows_help_on_stderr(_tracing: &Tracing) {
    let ctx = TestContext::new();

    let outputs = ctx.cli([flag::YES, cmd::NEW]).await;
    assert_eq!(outputs.exit_code(), Some(2));
    assert!(outputs.stderr_contains("APPLICATION_PATH must be specified"));
    assert!(outputs.stderr_contains(pattern::HELP_USAGE));
    assert!(outputs.stderr_contains("Available languages"));
    assert!(!outputs.stdout_contains("APPLICATION_PATH must be specified"));
    assert!(!outputs.stdout_contains(pattern::HELP_USAGE));
    assert!(!outputs.stdout_contains("Available languages"));

    let outputs = ctx.cli([flag::YES, cmd::NEW, "test-app-no-template"]).await;
    assert_eq!(outputs.exit_code(), Some(2));
    assert!(outputs.stderr_contains("at least one template must be specified"));
    assert!(outputs.stderr_contains(pattern::HELP_USAGE));
    assert!(!outputs.stdout_contains(pattern::HELP_USAGE));

    // With structured output formats stdout stays clean
    let outputs = ctx.cli([flag::YES, flag::FORMAT, "json", cmd::NEW]).await;
    assert_eq!(outputs.exit_code(), Some(2));
    assert!(outputs.stderr_contains(pattern::HELP_USAGE));
    assert_eq!(outputs.stdout().count(), 0);
}

/// `profile new` without a name starts an interactive wizard; in non-interactive mode that is a
/// usage error reported like clap does, with or without `--yes`. The same goes for
/// `--auth static` without a token.
#[test]
async fn profile_new_without_input_in_non_interactive_mode_shows_help_on_stderr(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();

    for args in [
        vec![cmd::PROFILE, cmd::NEW],
        vec![flag::YES, cmd::PROFILE, cmd::NEW],
    ] {
        let outputs = ctx.cli(args).await;
        assert_eq!(outputs.exit_code(), Some(2));
        assert!(outputs.stderr_contains("NAME must be specified"));
        assert!(outputs.stderr_contains(pattern::HELP_USAGE));
        assert!(!outputs.stdout_contains(pattern::HELP_USAGE));
    }

    let outputs = ctx
        .cli([cmd::PROFILE, cmd::NEW, "my-profile", "--auth", "static"])
        .await;
    assert_eq!(outputs.exit_code(), Some(2));
    assert!(outputs.stderr_contains("--auth static requires --static-token"));
    assert!(outputs.stderr_contains(pattern::HELP_USAGE));

    // Creating and then re-creating the same profile is refused
    let outputs = ctx
        .cli([
            cmd::PROFILE,
            cmd::NEW,
            "my-profile",
            "--auth",
            "static",
            "--static-token",
            "token",
        ])
        .await;
    assert!(outputs.success_or_dump());
    let outputs = ctx
        .cli([
            cmd::PROFILE,
            cmd::NEW,
            "my-profile",
            "--auth",
            "static",
            "--static-token",
            "token",
        ])
        .await;
    assert!(!outputs.success());
    assert!(outputs.stdout_contains("already exists"));
}

#[test]
async fn app_upgrades_old_manifests_before_build(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let manifest_path = ctx.cwd_path_join("golem.yaml");
    let included_manifest_path = ctx.cwd_path_join("included.yaml");
    let artifact = ctx.cwd_path_join("component.wasm");
    let bytes = wat::parse_str(r#"(component $original (@custom "version" "3.2.1"))"#).unwrap();
    fs::write(&artifact, &bytes).unwrap();
    super::backdate_mtime(&artifact);
    let modified = std::fs::metadata(&artifact).unwrap().modified().unwrap();

    for version in ["1.5.0", "1.6.0"] {
        let old_manifest = formatdoc! {"
            # $schema: https://schema.golem.cloud/app/golem/{version}/golem.schema.json
            manifestVersion: {version}
            app: test-app-old-manifest
            includes:
              - included.yaml
            environments:
              local:
                server: local
            components:
              app:main:
                templates: shared
                componentWasm: component.wasm
                outputWasm: staged.wasm
        "};
        fs::write_str(&manifest_path, old_manifest).unwrap();
        fs::write_str(
            &included_manifest_path,
            indoc! {"
                componentTemplates:
                  shared:
                    outputWasm: inherited-staged.wasm
            "},
        )
        .unwrap();
        let before = snapshot_dir(ctx.cwd_path());

        let help = ctx.cli(cmd::NO_ARGS).await;
        assert!(help.stderr_contains(pattern::HELP_USAGE));
        assert!(!help.stderr_contains("This action requires confirmation"));
        assert_eq!(snapshot_dir(ctx.cwd_path()), before);

        let unconfirmed = ctx.cli([cmd::BUILD, flag::STEP, "build"]).await;
        assert!(!unconfirmed.success());
        assert!(unconfirmed.stderr_contains("This action requires confirmation"));
        assert_eq!(snapshot_dir(ctx.cwd_path()), before);

        let confirmed = ctx.cli([flag::YES, cmd::BUILD, flag::STEP, "build"]).await;
        assert!(confirmed.success_or_dump());
        for path in [&manifest_path, &included_manifest_path] {
            let source = fs::read_to_string(path).unwrap();
            let value: serde_yaml::Value = serde_yaml::from_str(&source).unwrap();
            assert_eq!(value["manifestVersion"], "2.0.0");
            assert!(!source.contains("outputWasm"));
        }
        let upgraded = fs::read_to_string(&manifest_path).unwrap();
        assert!(upgraded.contains("/2.0.0-dev.1/golem.schema.json"));
        assert!(upgraded.contains("componentWasm: component.wasm"));
        assert!(!ctx.cwd_path_join("staged.wasm").exists());
        assert!(!ctx.cwd_path_join("inherited-staged.wasm").exists());
        assert_eq!(fs::read(&artifact).unwrap(), bytes);
        assert_eq!(
            std::fs::metadata(&artifact).unwrap().modified().unwrap(),
            modified
        );

        let repeated = ctx.cli([cmd::BUILD, flag::STEP, "build"]).await;
        assert!(repeated.success_or_dump());
        assert!(!repeated.stderr_contains("automatic application manifest upgrade"));
        assert_eq!(fs::read_to_string(&manifest_path).unwrap(), upgraded);
    }
}

#[test]
async fn app_manifest_upgrade_rejects_staged_references_without_writes(_tracing: &Tracing) {
    let ctx = TestContext::new();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        indoc! {"
        manifestVersion: 1.6.0
        app: unsafe-upgrade
        includes: [included.yaml]
        components:
          app:main:
            componentWasm: component.wasm
            outputWasm: staged.wasm
    "},
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("included.yaml"),
        indoc! {"
        manifestVersion: 1.6.0
        customCommands:
          export:
          - command: cp staged.wasm exported.wasm
    "},
    )
    .unwrap();
    let before = snapshot_dir(ctx.cwd_path());
    let outputs = ctx.cli([flag::YES, cmd::BUILD, flag::STEP, "build"]).await;
    assert!(!outputs.success());
    assert!(outputs.stderr_contains("removed outputWasm path 'staged.wasm'"));
    assert_eq!(snapshot_dir(ctx.cwd_path()), before);
}

#[test]
async fn app_new_with_many_components_and_then_help_in_app_folder(_tracing: &Tracing) {
    let app_name = "test-app-name";

    let mut ctx = TestContext::new();
    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            app_name,
            flag::TEMPLATE,
            "ts",
            flag::TEMPLATE,
            "rust",
        ])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);

    let manifest = fs::read_to_string(ctx.cwd_path_join("golem.yaml")).unwrap();
    let document: serde_yaml::Value = serde_yaml::from_str(&manifest).unwrap();
    assert_eq!(
        document["manifestVersion"].as_str(),
        Some(versions::sdk::MANIFEST)
    );
    assert!(manifest.contains(&format!(
        "https://schema.golem.cloud/app/golem/{}/golem.schema.json",
        golem_cli::manifest_schema_version!()
    )));

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "ts",
            flag::COMPONENT_NAME,
            "app:typescript",
        ])
        .await;
    assert!(outputs.success_or_dump());

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "rust",
            flag::COMPONENT_NAME,
            "app:rust",
        ])
        .await;
    assert!(outputs.success_or_dump());

    let outputs = ctx.cli(cmd::NO_ARGS).await;
    assert!(!outputs.success());
    assert!(outputs.stderr_contains(pattern::HELP_USAGE));
    assert!(outputs.stderr_contains(pattern::HELP_APPLICATION_COMPONENTS));
    assert!(outputs.stderr_contains("app:rust"));
    assert!(outputs.stderr_contains("app:typescript"));
    assert!(outputs.stderr_contains(pattern::HELP_APPLICATION_CUSTOM_COMMANDS));
    assert!(outputs.stderr_contains("npm-install"));
}

#[test]
async fn app_new_with_failing_template_plan_leaves_single_component_app_unchanged(
    _tracing: &Tracing,
) {
    let app_name = "test-app-failing-plan";

    let mut ctx = TestContext::new();
    std::fs::create_dir_all(ctx.cwd_path_join(app_name)).unwrap();
    ctx.cd(app_name);

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, ".", flag::TEMPLATE, "ts"])
        .await;
    assert!(outputs.success_or_dump());

    // An edited skill file cannot be merged with the template's, so the template plan for a
    // second component fails after the layout upgrade is planned.
    let skill = ctx.cwd_path_join(".agents/skills/golem-new-project/SKILL.md");
    let edited = format!("{}\nedited\n", fs::read_to_string(&skill).unwrap());
    fs::write_str(&skill, edited).unwrap();

    let before = snapshot_dir(ctx.cwd_path());

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "ts",
            flag::COMPONENT_NAME,
            &format!("{app_name}:ts-second"),
        ])
        .await;
    assert!(!outputs.success());
    assert!(outputs.stdout_contains("Already existing non-mergeable files"));

    assert_eq!(snapshot_dir(ctx.cwd_path()), before);
}

#[test]
async fn app_new_with_overlapping_layout_upgrades_leaves_app_unchanged(_tracing: &Tracing) {
    let app_name = "test-app-two-flat";

    let mut ctx = TestContext::new();
    std::fs::create_dir_all(ctx.cwd_path_join(app_name)).unwrap();
    ctx.cd(app_name);

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, ".", flag::TEMPLATE, "ts"])
        .await;
    assert!(outputs.success_or_dump());

    // Two components in the flat layout: promoting both would move the same root files.
    let manifest_path = ctx.cwd_path_join("golem.yaml");
    let mut manifest: JsonValue =
        serde_yaml::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
    manifest["components"][format!("{app_name}:ts-other")] =
        serde_json::json!({ "dir": "", "templates": "ts" });
    fs::write_str(&manifest_path, serde_yaml::to_string(&manifest).unwrap()).unwrap();

    let before = snapshot_dir(ctx.cwd_path());

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "ts",
            flag::COMPONENT_NAME,
            &format!("{app_name}:ts-third"),
        ])
        .await;
    assert!(!outputs.success());
    assert!(outputs.stdout_contains("Overlapping move paths in plan"));

    assert_eq!(snapshot_dir(ctx.cwd_path()), before);
}

#[test]
async fn app_new_with_missing_layout_upgrade_source_leaves_app_unchanged(_tracing: &Tracing) {
    let app_name = "test-app-missing-source";

    let mut ctx = TestContext::new();
    std::fs::create_dir_all(ctx.cwd_path_join(app_name)).unwrap();
    ctx.cd(app_name);

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, ".", flag::TEMPLATE, "ts"])
        .await;
    assert!(outputs.success_or_dump());

    // The layout upgrade moves `src` first and `tsconfig.json` after it, so a missing
    // `tsconfig.json` must fail the validation before `src` moves.
    std::fs::remove_file(ctx.cwd_path_join("tsconfig.json")).unwrap();

    let before = snapshot_dir(ctx.cwd_path());

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "ts",
            flag::COMPONENT_NAME,
            &format!("{app_name}:ts-second"),
        ])
        .await;
    assert!(!outputs.success());
    assert!(outputs.stdout_contains("Source path does not exist"));

    assert_eq!(snapshot_dir(ctx.cwd_path()), before);
}

#[test]
async fn app_new_adds_template_to_component_without_dir_in_manifest(_tracing: &Tracing) {
    let app_name = "test-app-no-dir";

    let mut ctx = TestContext::new();
    std::fs::create_dir_all(ctx.cwd_path_join(app_name)).unwrap();
    ctx.cd(app_name);

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, ".", flag::TEMPLATE, "ts"])
        .await;
    assert!(outputs.success_or_dump());

    let manifest_path = ctx.cwd_path_join("golem.yaml");
    let manifest = fs::read_to_string(&manifest_path).unwrap();
    assert!(manifest.contains("    dir: \"\"\n"));
    fs::write_str(&manifest_path, manifest.replace("    dir: \"\"\n", "")).unwrap();

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, ".", flag::TEMPLATE, "ts/json"])
        .await;
    assert!(outputs.success_or_dump());

    assert!(ctx.cwd_path_join("src/task-agent.ts").is_file());
    assert!(!ctx.cwd_path_join(",").exists());
}

#[test]
async fn app_new_adds_template_to_component_of_included_manifest(_tracing: &Tracing) {
    let app_name = "test-app-included";

    let mut ctx = TestContext::new();
    std::fs::create_dir_all(ctx.cwd_path_join(app_name)).unwrap();
    ctx.cd(app_name);

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, ".", flag::TEMPLATE, "ts"])
        .await;
    assert!(outputs.success_or_dump());

    // Keep source files and declarations in different directories, with no conventional manifest name.
    std::fs::create_dir_all(ctx.cwd_path_join("sub")).unwrap();
    std::fs::create_dir_all(ctx.cwd_path_join("declarations")).unwrap();
    std::fs::create_dir_all(ctx.cwd_path_join("api")).unwrap();
    std::fs::rename(ctx.cwd_path_join("src"), ctx.cwd_path_join("sub/src")).unwrap();
    std::fs::rename(
        ctx.cwd_path_join("tsconfig.json"),
        ctx.cwd_path_join("sub/tsconfig.json"),
    )
    .unwrap();
    let component_entry = format!("  {app_name}:ts-main:\n    dir: ../sub\n    templates: ts\n");
    fs::write_str(
        ctx.cwd_path_join("declarations/component.yaml"),
        format!(
            "# component comment\nmanifestVersion: {}\ncomponents:\n{component_entry}",
            versions::sdk::MANIFEST
        ),
    )
    .unwrap();
    let manifest_path = ctx.cwd_path_join("application.yaml");
    std::fs::rename(ctx.cwd_path_join("golem.yaml"), &manifest_path).unwrap();
    let root_component_entry =
        format!("components:\n  {app_name}:ts-main:\n    dir: \"\"\n    templates: ts\n");
    let manifest = fs::read_to_string(&manifest_path).unwrap();
    assert!(manifest.contains(&root_component_entry));
    let manifest = manifest.replace(
        &root_component_entry,
        "includes:\n  - declarations/component.yaml\n  - api/exposure.yaml\n",
    );
    let mut root: serde_yaml::Value = serde_yaml::from_str(&manifest).unwrap();
    let http_api = root.as_mapping_mut().unwrap().remove("httpApi").unwrap();
    fs::write_str(
        &manifest_path,
        format!("# root comment\n{}", serde_yaml::to_string(&root).unwrap()),
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("api/exposure.yaml"),
        format!(
            "# deployment comment\nmanifestVersion: {}\n{}",
            versions::sdk::MANIFEST,
            serde_yaml::to_string(&serde_json::json!({"httpApi": http_api})).unwrap()
        ),
    )
    .unwrap();

    for _ in 0..2 {
        let outputs = ctx
            .cli([
                "--app-manifest-path",
                "application.yaml",
                flag::YES,
                cmd::NEW,
                ".",
                flag::TEMPLATE,
                "ts/json",
            ])
            .await;
        assert!(outputs.success_or_dump());
    }

    assert!(ctx.cwd_path_join("sub/src/task-agent.ts").is_file());
    assert!(!ctx.cwd_path_join("src").exists());
    assert!(
        !fs::read_to_string(&manifest_path)
            .unwrap()
            .contains(&format!("{app_name}:ts-main"))
    );
    assert!(
        fs::read_to_string(ctx.cwd_path_join("declarations/component.yaml"))
            .unwrap()
            .contains(&format!("{app_name}:ts-main"))
    );
    let component = fs::read_to_string(ctx.cwd_path_join("declarations/component.yaml")).unwrap();
    assert!(component.contains("# component comment"));
    let component: serde_yaml::Value = serde_yaml::from_str(&component).unwrap();
    assert_eq!(
        component["components"][format!("{app_name}:ts-main")]["dir"],
        "../sub"
    );
    let root = fs::read_to_string(&manifest_path).unwrap();
    assert!(root.contains("# root comment"));
    let root: serde_yaml::Value = serde_yaml::from_str(&root).unwrap();
    assert!(
        root["httpApi"]["deployments"]["local"]
            .as_sequence()
            .unwrap()
            .iter()
            .any(|entry| entry["agents"]["TaskAgent"].is_mapping())
    );
    let api = fs::read_to_string(ctx.cwd_path_join("api/exposure.yaml")).unwrap();
    assert!(api.contains("# deployment comment"));
    let api: serde_yaml::Value = serde_yaml::from_str(&api).unwrap();
    let deployments = api["httpApi"]["deployments"]["local"]
        .as_sequence()
        .unwrap();
    assert!(
        !deployments
            .iter()
            .any(|entry| entry["agents"]["TaskAgent"].is_mapping())
    );
    assert!(
        deployments
            .iter()
            .any(|entry| entry["agents"]["CounterAgent"].is_mapping())
    );
    assert!(!ctx.cwd_path_join("golem.yaml").exists());
}

#[test]
async fn app_new_adds_template_to_scala_component_of_included_manifest(_tracing: &Tracing) {
    let app_name = "test-app-scala-included";

    let mut ctx = TestContext::new();
    std::fs::create_dir_all(ctx.cwd_path_join(app_name)).unwrap();
    ctx.cd(app_name);

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, ".", flag::TEMPLATE, "scala"])
        .await;
    assert!(outputs.success_or_dump());

    // Move the component into `sub/`, declared by an included manifest without a `dir`. The
    // component sbt file stays at the application root, points to `sub` and has a custom
    // dependency.
    let component_sbt_name = "test_app_scala_included_scala_main.sbt";
    let component_sbt = ctx.cwd_path_join(component_sbt_name);
    let custom_dependency =
        "libraryDependencies += \"org.example\" % \"custom-library\" % \"1.0\",";
    let sbt = fs::read_to_string(&component_sbt).unwrap();
    assert!(sbt.contains(".in(file(\"\"))"), "{sbt}");
    fs::write_str(
        &component_sbt,
        sbt.replace(".in(file(\"\"))", ".in(file(\"sub\"))")
            .replace(
                "    name := ",
                &format!("    {custom_dependency}\n    name := "),
            ),
    )
    .unwrap();
    std::fs::create_dir_all(ctx.cwd_path_join("sub")).unwrap();
    std::fs::rename(ctx.cwd_path_join("src"), ctx.cwd_path_join("sub/src")).unwrap();
    let component_entry = format!("  {app_name}:scala-main:\n    templates: scala\n");
    fs::write_str(
        ctx.cwd_path_join("sub/golem.yaml"),
        format!(
            "manifestVersion: {}\ncomponents:\n{component_entry}",
            versions::sdk::MANIFEST
        ),
    )
    .unwrap();
    let manifest_path = ctx.cwd_path_join("golem.yaml");
    let root_component_entry =
        format!("components:\n  {app_name}:scala-main:\n    dir: \"\"\n    templates: scala\n");
    let manifest = fs::read_to_string(&manifest_path).unwrap();
    assert!(manifest.contains(&root_component_entry));
    fs::write_str(
        &manifest_path,
        manifest.replace(&root_component_entry, "includes:\n  - sub/golem.yaml\n"),
    )
    .unwrap();

    for _ in 0..2 {
        let outputs = ctx
            .cli([flag::YES, cmd::NEW, ".", flag::TEMPLATE, "scala/json"])
            .await;
        assert!(outputs.success_or_dump());
    }

    assert!(!ctx.cwd_path_join("sub").join(component_sbt_name).exists());
    let sbt = fs::read_to_string(&component_sbt).unwrap();
    assert!(sbt.contains(custom_dependency), "{sbt}");
    assert!(sbt.contains(".in(file(\"sub\"))"), "{sbt}");
    assert!(ctx.cwd_path_join("sub/src/main/scala").is_dir());
    assert!(!ctx.cwd_path_join("src").exists());
    assert!(
        !fs::read_to_string(&manifest_path)
            .unwrap()
            .contains(&format!("{app_name}:scala-main"))
    );
    assert!(
        fs::read_to_string(ctx.cwd_path_join("sub/golem.yaml"))
            .unwrap()
            .contains(&format!("{app_name}:scala-main"))
    );
}

#[test]
async fn app_new_keeps_customized_scala_build_files_when_upgrading_layout(_tracing: &Tracing) {
    let app_name = "test-app-scala-merge";

    let mut ctx = TestContext::new();
    std::fs::create_dir_all(ctx.cwd_path_join(app_name)).unwrap();
    ctx.cd(app_name);

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, ".", flag::TEMPLATE, "scala"])
        .await;
    assert!(outputs.success_or_dump());

    let component_sbt = std::fs::read_dir(ctx.cwd_path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.extension().is_some_and(|ext| ext == "sbt")
                && path.file_name().is_some_and(|name| name != "build.sbt")
        })
        .expect("component sbt file");

    let append = |path: &Path, line: &str| {
        let contents = format!("{}{line}\n", fs::read_to_string(path).unwrap());
        fs::write_str(path, contents).unwrap();
    };
    append(&component_sbt, "// customized component");
    let build_sbt = ctx.cwd_path_join("build.sbt");
    let multiline_scala_version = fs::read_to_string(&build_sbt).unwrap().replace(
        "ThisBuild / scalaVersion := ",
        "ThisBuild / scalaVersion :=\n  ",
    );
    fs::write_str(&build_sbt, multiline_scala_version).unwrap();
    append(&build_sbt, "ThisBuild / organization := \"customized\"");
    append(
        &ctx.cwd_path_join("project/plugins.sbt"),
        "addSbtPlugin(\"org.scalameta\" % \"sbt-scalafmt\" % \"2.5.2\")",
    );

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "scala",
            flag::COMPONENT_NAME,
            &format!("{app_name}:scala-second"),
        ])
        .await;
    assert!(outputs.success_or_dump());

    let component_sbt = fs::read_to_string(&component_sbt).unwrap();
    assert!(component_sbt.contains("// customized component"));
    assert!(component_sbt.contains(".in(file(\"scala-main\"))"));
    let build_sbt = fs::read_to_string(&build_sbt).unwrap();
    assert!(build_sbt.contains("ThisBuild / organization := \"customized\""));
    assert_eq!(build_sbt.matches("scalaVersion").count(), 1, "{build_sbt}");
    assert!(
        build_sbt.starts_with("ThisBuild / scalaVersion := \""),
        "{build_sbt}"
    );
    assert_eq!(build_sbt.lines().count(), 2, "{build_sbt}");
    assert!(
        fs::read_to_string(ctx.cwd_path_join("project/plugins.sbt"))
            .unwrap()
            .contains("sbt-scalafmt")
    );
    assert!(ctx.cwd_path_join("scala-main/src").is_dir());
    assert!(!ctx.cwd_path_join("src").exists());
}

#[test]
async fn app_new_with_unrecognized_scala_setting_leaves_app_unchanged(_tracing: &Tracing) {
    let app_name = "test-app-scala-unrecognized";

    let mut ctx = TestContext::new();
    std::fs::create_dir_all(ctx.cwd_path_join(app_name)).unwrap();
    ctx.cd(app_name);

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, ".", flag::TEMPLATE, "scala"])
        .await;
    assert!(outputs.success_or_dump());

    // The merge cannot replace a template-owned setting in a form that it does not recognize.
    fs::write_str(
        ctx.cwd_path_join("build.sbt"),
        "inThisBuild(Seq(scalaVersion := \"3.3.0\"))\n",
    )
    .unwrap();

    let before = snapshot_dir(ctx.cwd_path());

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "scala",
            flag::COMPONENT_NAME,
            &format!("{app_name}:scala-second"),
        ])
        .await;
    assert!(!outputs.success());
    assert!(outputs.stdout_contains("cannot merge `scalaVersion`"));

    assert_eq!(snapshot_dir(ctx.cwd_path()), before);
}

fn snapshot_dir(root: &Path) -> std::collections::BTreeMap<String, Option<Vec<u8>>> {
    walkdir::WalkDir::new(root)
        .into_iter()
        .filter_entry(|entry| entry.file_name() != "golem-temp")
        .map(|entry| {
            let entry = entry.unwrap();
            let rel_path = entry
                .path()
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .to_string();
            let contents = entry
                .file_type()
                .is_file()
                .then(|| std::fs::read(entry.path()).unwrap());
            (rel_path, contents)
        })
        .collect()
}

#[test]
async fn moonbit_component_build_waits_for_independently_buildable_agent_provider(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer/producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");
    let guest_bridge_manifest =
        ctx.cwd_path_join("golem-temp/bridge-sdk/moonbit/internal/bar-agent-guest-client/moon.mod");
    let guest_bridge_dir = guest_bridge_manifest.parent().unwrap();

    let producer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:producer", &producer_final_wasm);
    let producer_extracted_component_metadata =
        format!("app:producer-{producer_final_wasm_hash}.json");
    fs::write_str(
        ctx.cwd_path_join("producer-agent-types.json"),
        extracted_metadata_json(
            &fs::read_to_string(
                crate::crate_path().join(
                    "test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json",
                ),
            )
            .unwrap(),
        ),
    )
    .unwrap();
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    fs::create_dir_all(ctx.cwd_path_join("golem-temp/extracted-component-metadata")).unwrap();
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("producer")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("moon.mod"),
        "name = \"moonbit-guest-bridge-order\"\nversion = \"0.0.1\"\npreferred_target = \"wasm\"\nimport {\n}\n",
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("moon.work"),
        golem_cli::sdk_overrides::sdk_overrides()
            .unwrap()
            .moonbit_workspace(),
    )
    .unwrap();
    super::add_moonbit_local_dependency(
        &ctx,
        "bar-agent-guest-client",
        guest_bridge_dir.to_str().unwrap(),
    );
    fs::write_str(
        ctx.cwd_path_join("producer/moon.work"),
        "members = [\".\"]\n",
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("producer/moon.mod"),
        indoc! {r#"
            name = "moonbit-guest-bridge-provider"
            version = "0.0.1"
            preferred_target = "wasm"
        "#},
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("producer/moon.pkg"),
        "options(\"is-main\": true)\n",
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("producer/main.mbt"), "fn main {}\n").unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/moon.pkg"),
        "options(\"is-main\": true)\n",
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/main.mbt"), "fn main {}\n").unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: moonbit-agent-guest-bridge-order

            environments:
              local:
                server: local

            components:
              app:producer:
                templates: moonbit
                dir: producer
                buildMergeMode: replace
                componentWasm: producer-final.wasm
                build:
                  - command: moon build --target wasm
                  - command: cp -p {producer_wasm} producer-final.wasm
                  - command: touch -t 200001010000 producer-final.wasm
                  - command: cp ../producer-agent-types.json ../golem-temp/extracted-component-metadata/{producer_extracted_component_metadata}

              app:consumer:
                templates: moonbit
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: moon build --target wasm
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: touch -t 200001010000 consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    assert!(!guest_bridge_manifest.exists());

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(guest_bridge_manifest.exists());
}

#[cfg(unix)]
mod moon_dependency_tests {
    use super::*;
    use test_r::test;

    #[test]
    async fn moon_dependency_preparation_is_cached_per_module_root(_tracing: &Tracing) {
        use std::os::unix::fs::PermissionsExt;

        let mut ctx = TestContext::new();
        let fake_bin = ctx.cwd_path_join("fake-bin");
        let fake_moon = fake_bin.join("moon");
        fs::create_dir_all(&fake_bin).unwrap();
        fs::write_str(
            &fake_moon,
            indoc! {r#"
            #!/bin/sh
            set -eu
            case "${1:-}" in
              update)
                test ! -f registry-index
                : > registry-index
                ;;
              tree)
                test "$*" = "tree --package --target wasm"
                test -f registry-index
                test ! -f preparation-forbidden
                mkdir -p .mooncakes
                : > .mooncakes/prepared
                ;;
              build)
                test -f .mooncakes/prepared
                : > "build-ran${2:-}"
                ;;
              *)
                exit 2
                ;;
            esac
        "#},
        )
        .unwrap();
        std::fs::set_permissions(&fake_moon, std::fs::Permissions::from_mode(0o755)).unwrap();
        ctx.add_env_var(
            "PATH",
            format!(
                "{}:{}",
                fake_bin.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        );

        let moon_mod = indoc! {r#"
        name = "identical-module"
        version = "0.0.1"
        preferred_target = "wasm"
    "#};
        for module in ["a", "b"] {
            fs::create_dir_all(ctx.cwd_path_join(module)).unwrap();
            fs::write_str(ctx.cwd_path_join(format!("{module}/moon.mod")), moon_mod).unwrap();
        }
        fs::create_dir_all(ctx.cwd_path_join("b/.mooncakes")).unwrap();
        fs::write_str(ctx.cwd_path_join("b/registry-index"), "cached index").unwrap();

        fs::write_str(
            ctx.cwd_path_join("golem.yaml"),
            formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: moon-dependency-preparation-cache

            environments:
              local:
                server: local

            components:
              app:a:
                dir: a
                componentWasm: component.wasm
                customCommands:
                  verify-module-preparation:
                    - command: moon build
                  verify-cached-preparation:
                    - command: moon build --release

              app:b:
                dir: b
                componentWasm: component.wasm
                customCommands:
                  verify-module-preparation:
                    - command: moon build
                  verify-cached-preparation:
                    - command: moon build --release
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
        )
        .unwrap();

        let outputs = ctx.cli(["exec", "verify-module-preparation"]).await;
        assert!(outputs.success_or_dump());
        assert!(ctx.cwd_path_join("a/.mooncakes/prepared").exists());
        assert!(ctx.cwd_path_join("b/.mooncakes/prepared").exists());

        for module in ["a", "b"] {
            fs::write_str(
                ctx.cwd_path_join(format!("{module}/preparation-forbidden")),
                "",
            )
            .unwrap();
        }
        let outputs = ctx.cli(["exec", "verify-cached-preparation"]).await;
        assert!(outputs.success_or_dump());
        for module in ["a", "b"] {
            assert!(
                ctx.cwd_path_join(format!("{module}/build-ran--release"))
                    .exists()
            );
        }
    }

    #[test]
    async fn moon_dependency_preparation_uses_physical_ancestor_for_parent_dir(_tracing: &Tracing) {
        use std::os::unix::fs::PermissionsExt;

        let mut ctx = TestContext::new();
        let fake_bin = ctx.cwd_path_join("fake-bin");
        let fake_moon = fake_bin.join("moon");
        fs::create_dir_all(&fake_bin).unwrap();
        fs::write_str(
            &fake_moon,
            indoc! {r#"
            #!/bin/sh
            set -eu
            case "${1:-}" in
              update)
                : > registry-index
                ;;
              tree)
                test "$*" = "tree --package --target wasm"
                test -f registry-index
                mkdir -p .mooncakes
                : > .mooncakes/prepared
                ;;
              build)
                test -f ../.mooncakes/prepared
                ;;
              *)
                exit 2
                ;;
            esac
        "#},
        )
        .unwrap();
        std::fs::set_permissions(&fake_moon, std::fs::Permissions::from_mode(0o755)).unwrap();
        ctx.add_env_var(
            "PATH",
            format!(
                "{}:{}",
                fake_bin.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        );

        let moon_mod = indoc! {r#"
        name = "module"
        version = "0.0.1"
        preferred_target = "wasm"
    "#};
        fs::write_str(ctx.cwd_path_join("moon.mod"), moon_mod).unwrap();
        fs::create_dir_all(ctx.cwd_path_join("component/nested")).unwrap();
        fs::write_str(ctx.cwd_path_join("component/nested/moon.mod"), moon_mod).unwrap();
        fs::write_str(
            ctx.cwd_path_join("golem.yaml"),
            formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: moon-dependency-preparation-parent-dir

            environments:
              local:
                server: local

            components:
              app:component:
                dir: component
                componentWasm: component.wasm
                customCommands:
                  verify-module-preparation:
                    - command: moon build
                      dir: nested/..
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
        )
        .unwrap();

        let outputs = ctx.cli(["exec", "verify-module-preparation"]).await;
        assert!(outputs.success_or_dump());
        assert!(ctx.cwd_path_join(".mooncakes/prepared").exists());
        assert!(
            !ctx.cwd_path_join("component/nested/.mooncakes/prepared")
                .exists()
        );
    }
}

#[test]
async fn custom_scala_component_build_waits_for_agent_and_tool_guest_bridge_sdks(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let agent_types: JsonValue = serde_json::from_str(
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let metadata = ExtractedComponentMetadata {
        oplog_processor_config: None,
        agent_types: serde_json::from_value(agent_types).unwrap(),
        tools: vec![echo_tool()],
        tool_middlewares: Vec::new(),
    };

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_full_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &serde_json::to_string(&metadata).unwrap(),
    );
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: custom-scala-guest-bridge-order

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: producer-final.wasm

              app:consumer:
                templates: scala
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                  tools:
                    - app:producer/echo
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/scala/internal/bar-agent-guest-client/build.sbt
                  - command: test -f ../golem-temp/bridge-sdk/scala/internal/bar-agent-guest-client/project/plugins.sbt
                  - command: test -f ../golem-temp/bridge-sdk/scala/internal/echo-tool-guest-client/build.sbt
                  - command: test -f ../golem-temp/bridge-sdk/scala/internal/echo-tool-guest-client/project/plugins.sbt
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: touch -t 200001010000 consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}

            bridge:
              scala:
                internal:
                  agents: BarAgent
                  tools: echo
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/scala/internal/bar-agent-guest-client/build.sbt")
            .exists()
    );
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/scala/internal/echo-tool-guest-client/build.sbt")
            .exists()
    );
}

#[test]
async fn custom_typescript_component_build_waits_for_agent_and_tool_guest_bridge_sdks(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let agent_types: JsonValue = serde_json::from_str(
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let metadata = ExtractedComponentMetadata {
        oplog_processor_config: None,
        agent_types: serde_json::from_value(agent_types).unwrap(),
        tools: vec![echo_tool()],
        tool_middlewares: Vec::new(),
    };

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_full_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &serde_json::to_string(&metadata).unwrap(),
    );
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: custom-typescript-guest-bridge-order

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: producer-final.wasm

              app:consumer:
                templates: ts
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                  tools:
                    - app:producer/echo
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/ts/internal/bar-agent-guest-client/package.json
                  - command: test -f ../golem-temp/bridge-sdk/ts/internal/bar-agent-guest-client/bar-agent-guest-client.ts
                  - command: test -f ../golem-temp/bridge-sdk/ts/internal/echo-tool-guest-client/package.json
                  - command: test -f ../golem-temp/bridge-sdk/ts/internal/echo-tool-guest-client/echo-tool-guest-client.ts
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: touch -t 200001010000 consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}

            bridge:
              ts:
                internal:
                  agents: BarAgent
                  tools: echo
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join(
            "golem-temp/bridge-sdk/ts/internal/bar-agent-guest-client/bar-agent-guest-client.ts"
        )
        .exists()
    );
    assert!(
        ctx.cwd_path_join(
            "golem-temp/bridge-sdk/ts/internal/echo-tool-guest-client/echo-tool-guest-client.ts"
        )
        .exists()
    );
}

fn echo_tool() -> Tool {
    let doc = |summary: &str| Doc {
        summary: summary.to_string(),
        description: String::new(),
        examples: vec![],
    };
    Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree {
            nodes: vec![golem_common::schema::tool::CommandNode {
                name: "echo".to_string(),
                aliases: vec![],
                doc: doc("echo"),
                http: None,
                globals: Globals::default(),
                subcommands: vec![],
                body: Some(CommandBody {
                    prompt_hint: None,
                    resource_read: None,
                    positionals: Positionals {
                        fixed: vec![Positional {
                            name: "message".to_string(),
                            doc: doc("message"),
                            value_name: None,
                            type_: SchemaType::string(),
                            default: None,
                            required: true,
                            accepts_stdio: false,
                        }],
                        tail: None,
                    },
                    options: vec![],
                    flags: vec![],
                    constraints: vec![],
                    stdin: None,
                    stdout: None,
                    stderr: None,
                    result: Some(ToolResultSpec {
                        type_: SchemaType::string(),
                        doc: doc("result"),
                        formatters: vec![Formatter {
                            name: "json".to_string(),
                            doc: doc("json"),
                        }],
                        default_formatter: "json".to_string(),
                    }),
                    errors: vec![],
                    annotations: None,
                }),
            }],
        },
        schema: SchemaGraph::empty(),
    }
}

#[test]
#[timeout("2m")]
async fn tool_publication_only_plan_qualifies_stage_comparison(_tracing: &Tracing) {
    let mut ctx = TestContext::new();
    ctx.start_server().await;

    // Keep the component older than the metadata seeded below.
    let final_wasm = ctx.cwd_path_join("tools-final.wasm");
    fs::copy(
        workspace_path().join("sdks/ts/packages/golem-ts-sdk/wasm/agent_guest.wasm"),
        &final_wasm,
    )
    .unwrap();
    super::backdate_mtime(&final_wasm);
    let manifest = formatdoc! {r#"
        manifestVersion: {MANIFEST_VERSION}

        app: tool-publication-only-plan

        environments:
          local:
            server: local
            tools:
              defaults: []

        components:
          app:tools:
            componentWasm: tools-final.wasm

        tools:
          echo:
            component: app:tools
    "#, MANIFEST_VERSION = versions::sdk::MANIFEST};
    let manifest_path = ctx.cwd_path_join("golem.yaml");
    fs::write_str(&manifest_path, &manifest).unwrap();

    let build = ctx.cli([cmd::BUILD, flag::STEP, "build"]).await;
    assert!(build.success_or_dump());
    super::backdate_mtime(&final_wasm);
    let metadata = ExtractedComponentMetadata {
        oplog_processor_config: None,
        agent_types: Vec::new(),
        tools: vec![echo_tool()],
        tool_middlewares: Vec::new(),
    };
    seed_full_extracted_metadata(
        &ctx,
        "app:tools",
        &final_wasm,
        &serde_json::to_string(&metadata).unwrap(),
    );
    seed_extraction_marker(&ctx, "app:tools");

    let initial_deploy = ctx.cli([flag::YES, cmd::DEPLOY]).await;
    assert!(initial_deploy.success_or_dump());

    let publication_manifest = manifest.replace(
        "components:\n",
        "toolReleases:\n  local:\n    echo: {}\n\ncomponents:\n",
    );
    fs::write_str(&manifest_path, publication_manifest).unwrap();

    let plan = ctx.cli([cmd::DEPLOY, "--plan"]).await;
    assert!(plan.success_or_dump());
    assert!(
        plan.stdout_contains(
            "staging area with current deployment (tool publications excluded): SAME"
        ) || plan.stderr_contains(
            "staging area with current deployment (tool publications excluded): SAME"
        )
    );
    assert!(
        plan.stdout_contains("Tool publication plan:")
            || plan.stderr_contains("Tool publication plan:")
    );
    assert!(
        plan.stdout_contains("publish echo@1.0.0") || plan.stderr_contains("publish echo@1.0.0")
    );
}

#[test]
async fn dependency_and_explicit_guest_bridge_default_output_dedupe(_tracing: &Tracing) {
    dependency_and_explicit_guest_bridge_default_output_dedupe_with_matcher("BarAgent").await;
}

#[test]
async fn dependency_and_explicit_guest_bridge_default_output_dedupe_with_wildcard_matcher(
    _tracing: &Tracing,
) {
    dependency_and_explicit_guest_bridge_default_output_dedupe_with_matcher("\"*\"").await;
}

#[test]
async fn dependency_and_explicit_guest_bridge_default_output_dedupe_with_component_matcher(
    _tracing: &Tracing,
) {
    dependency_and_explicit_guest_bridge_default_output_dedupe_with_matcher("\"app:producer\"")
        .await;
}

async fn dependency_and_explicit_guest_bridge_default_output_dedupe_with_matcher(matcher: &str) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    );
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: default-output-explicit-and-dependency-guest-bridge

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: producer-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: touch -t 200001010000 consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}

            bridge:
              rust:
                internal:
                  agents: {matcher}
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn dependency_guest_bridge_coexists_with_default_external_bridge_output(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    );
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: dependency-and-external-default-output-bridge

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: producer-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: touch -t 200001010000 consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}

            bridge:
              rust:
                external:
                  agents: "*"
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/bar-agent-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn dependency_guest_bridge_coexists_with_external_bridge_using_same_output_dir_base(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: dependency-and-external-shared-output-bridge

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: producer-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: touch -t 200001010000 consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}

            bridge:
              rust:
                external:
                  agents: "*"
                  outputDir: golem-temp/bridge-sdk/rust/internal
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn manifest_guest_component_matcher_generates_for_selected_component_without_dependencies(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: explicit-guest-component-matcher-without-dependencies

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: producer-final.wasm

            bridge:
              rust:
                internal:
                  agents: app:producer
                  outputDir: bridge/rust-guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("bridge/rust-guest/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn explicit_guest_component_matcher_with_missing_wasm_is_not_silently_skipped_in_build_plan(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: explicit-guest-missing-component-matcher-with-dependency-build-plan

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: producer-final.wasm

              app:missing:
                componentWasm: missing-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                componentWasm: consumer-final.wasm

            bridge:
              rust:
                internal:
                  agents: app:missing
                  outputDir: bridge/rust-guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx.cli([cmd::BUILD, flag::STEP, "gen-bridge"]).await;
    assert!(!outputs.success());
    assert!(outputs.stdout_contains("Build requires existing file"));
    assert!(outputs.stdout_contains("missing-final.wasm"));
    assert!(
        !ctx.cwd_path_join("bridge/rust-guest/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn explicit_guest_wildcard_matcher_with_missing_wasm_is_not_silently_skipped_in_build_plan(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: explicit-guest-missing-wildcard-matcher

            environments:
              local:
                server: local

            components:
              app:missing:
                componentWasm: missing-final.wasm

            bridge:
              rust:
                internal:
                  agents: "*"
                  outputDir: bridge/rust-guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx.cli([cmd::BUILD, flag::STEP, "gen-bridge"]).await;
    assert!(!outputs.success());
    assert!(outputs.stdout_contains("Build requires existing file"));
    assert!(outputs.stdout_contains("missing-final.wasm"));
    assert!(!ctx.cwd_path_join("bridge").exists());
}

#[test]
async fn dependency_guest_bridge_enabled_for_rust_consumer(_tracing: &Tracing) {
    let ctx = TestContext::new();
    seed_empty_component(&ctx, "app:consumer", "consumer/consumer-final.wasm");
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let producer_agent_types = serde_json::json!([{
        "type_name": "BarAgent",
        "kind": "regular",
        "description": "",
        "constructor": {
            "description": "",
            "input_schema": {"tag": "parameters", "value": []}
        },
        "methods": [],
        "dependencies": [],
        "mode": "Durable",
        "serial": true,
        "snapshotting": {"type": "Disabled"}
    }])
    .to_string();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: dependency-rust-guest-bridge

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: producer-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer-final.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml")
            .exists()
    );

    let bridge = ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client");
    let source = bridge.join("src/lib.rs");
    let expected = fs::read(&source).unwrap();
    let manifest = bridge.join("Cargo.toml");
    let unrelated = bridge.join("consumer-output");
    for regenerate in [false, true, false] {
        fs::write(&unrelated, b"not a generator output").unwrap();
        super::backdate_mtime(&unrelated);
        if regenerate {
            for entry in walkdir::WalkDir::new(&bridge) {
                let entry = entry.unwrap();
                if entry.file_type().is_file() {
                    std::fs::File::options()
                        .write(true)
                        .open(entry.path())
                        .unwrap()
                        .set_modified(std::time::SystemTime::UNIX_EPOCH)
                        .unwrap();
                }
            }
        }
        let previous_modified = std::fs::metadata(&manifest).unwrap().modified().unwrap();
        let outputs = ctx
            .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
            .await;
        assert!(outputs.success_or_dump());
        assert_eq!(fs::read(&source).unwrap(), expected);
        assert_eq!(unrelated.exists(), !regenerate);
        if !regenerate {
            assert_eq!(
                std::fs::metadata(&manifest).unwrap().modified().unwrap(),
                previous_modified
            );
        }
    }
}

#[test]
async fn build_step_only_with_typed_dependency_does_not_require_final_wasm_metadata(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let component_wasm = placeholder_component_wasm(&ctx);
    let component_wasm = component_wasm.to_str().unwrap();

    fs::create_dir_all(ctx.cwd_path_join("provider")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: build-step-only-typed-dependency

            environments:
              local:
                server: local

            components:
              app:provider:
                dir: provider
                componentWasm: provider-final.wasm
                build:
                  - command: cp -p {component_wasm} provider-final.wasm

              app:consumer:
                dir: consumer
                dependencies:
                  agents:
                    - app:provider/BarAgent
                componentWasm: consumer-final.wasm
                build:
                  - command: cp -p {component_wasm} consumer-final.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx.cli([cmd::BUILD, flag::STEP, "build"]).await;
    assert!(outputs.success_or_dump());
    assert!(ctx.cwd_path_join("provider/provider-final.wasm").exists());
    assert!(ctx.cwd_path_join("consumer/consumer-final.wasm").exists());
}

#[test]
async fn selected_build_step_only_with_typed_dependency_does_not_require_final_wasm_metadata(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let component_wasm = placeholder_component_wasm(&ctx);
    let component_wasm = component_wasm.to_str().unwrap();

    fs::create_dir_all(ctx.cwd_path_join("provider")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-build-step-only-typed-dependency

            environments:
              local:
                server: local

            components:
              app:provider:
                dir: provider
                componentWasm: provider-final.wasm
                build:
                  - command: cp -p {component_wasm} provider-final.wasm

              app:consumer:
                dir: consumer
                dependencies:
                  agents:
                    - app:provider/BarAgent
                componentWasm: consumer-final.wasm
                build:
                  - command: cp -p {component_wasm} consumer-final.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, "app:consumer", flag::STEP, "build"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(ctx.cwd_path_join("consumer/consumer-final.wasm").exists());
}

#[test]
async fn gen_bridge_step_without_dependencies_does_not_extract_component_metadata(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();

    fs::create_dir_all(ctx.cwd_path_join("component")).unwrap();
    fs::write_str(ctx.cwd_path_join("component/final.wasm"), "not wasm").unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: gen-bridge-no-dependencies

            environments:
              local:
                server: local

            components:
              app:component:
                dir: component
                componentWasm: final.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx.cli([cmd::BUILD, flag::STEP, "gen-bridge"]).await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn selected_dependency_guest_bridge_builds_unbuilt_provider_before_consumer(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer/producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    fs::create_dir_all(ctx.cwd_path_join("producer")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("golem-temp/extracted-component-metadata")).unwrap();
    let producer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:producer", &producer_final_wasm);
    let producer_extracted_component_metadata =
        format!("app:producer-{producer_final_wasm_hash}.json");
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        ctx.cwd_path_join("producer-agent-types.json"),
        producer_agent_types,
    )
    .unwrap();
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-dependency-rust-guest-bridge-unbuilt-provider

            environments:
              local:
                server: local

            components:
              app:producer:
                dir: producer
                buildMergeMode: replace
                componentWasm: producer-final.wasm
                build:
                  - command: cp -p {producer_wasm} producer-final.wasm
                  - command: touch -t 200001010000 producer-final.wasm
                  - command: cp ../producer-agent-types.json ../golem-temp/extracted-component-metadata/{producer_extracted_component_metadata}

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: touch -t 200001010000 consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
#[timeout("900s")]
async fn selected_dependency_guest_bridge_reextracts_rebuilt_provider_metadata(_tracing: &Tracing) {
    let mut ctx = TestContext::new();
    let app_name = "stale-metadata-repro";

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            app_name,
            flag::TEMPLATE,
            "rust",
            flag::COMPONENT_NAME,
            "app:producer",
        ])
        .await;
    assert!(outputs.success_or_dump());
    ctx.cd(app_name);

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "rust",
            flag::COMPONENT_NAME,
            "app:consumer",
        ])
        .await;
    assert!(outputs.success_or_dump());

    let consumer_agent = ctx.cwd_path_join("app-consumer/src/counter_agent.rs");
    let consumer_source = fs::read_to_string(&consumer_agent)
        .unwrap()
        .replace("pub trait CounterAgent", "pub trait ConsumerAgent")
        .replace(
            "impl CounterAgent for CounterImpl",
            "impl ConsumerAgent for CounterImpl",
        );
    fs::write_str(&consumer_agent, consumer_source).unwrap();

    write_stale_metadata_reproducer_manifest(&ctx, false);

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());

    let producer_agent = ctx.cwd_path_join("app-producer/src/counter_agent.rs");
    let producer_source = fs::read_to_string(&producer_agent)
        .unwrap()
        .replace("pub trait CounterAgent", "pub trait RenamedAgent")
        .replace(
            "impl CounterAgent for CounterImpl",
            "impl RenamedAgent for CounterImpl",
        );
    fs::write_str(&producer_agent, producer_source).unwrap();

    let consumer_agent = ctx.cwd_path_join("app-consumer/src/counter_agent.rs");
    let consumer_source = fs::read_to_string(&consumer_agent)
        .unwrap()
        .replace(
            "use golem_rust::{agent_definition, agent_implementation, endpoint};",
            indoc! {r#"
                use golem_rust::{agent_definition, agent_implementation, endpoint};
                use renamed_agent_guest_client::RenamedAgent;
            "#}
            .trim_end(),
        )
        .replace(
            "    fn increment(&mut self) -> u32 {",
            "    fn increment(&mut self) -> u32 {\n        let _ = std::mem::size_of::<RenamedAgent>();",
        );
    assert!(consumer_source.contains("renamed_agent_guest_client::RenamedAgent"));
    assert!(consumer_source.contains("std::mem::size_of::<RenamedAgent>()"));
    fs::write_str(&consumer_agent, consumer_source).unwrap();

    let consumer_cargo_toml_path = ctx.cwd_path_join("app-consumer/Cargo.toml");
    let consumer_cargo_toml = fs::read_to_string(&consumer_cargo_toml_path).unwrap();
    fs::write_str(
        &consumer_cargo_toml_path,
        consumer_cargo_toml.replace(
            "[dependencies]",
            indoc! {r#"
                [dependencies]
                renamed-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/renamed-agent-guest-client" }
            "#}
            .trim_end(),
        ),
    )
    .unwrap();

    write_stale_metadata_reproducer_manifest(&ctx, true);
    remove_extracted_component_metadata(&ctx, "app:producer");

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:producer",
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(
        outputs.success_or_dump(),
        "producer metadata after failed rebuild: {}",
        extracted_component_metadata_for(&ctx, "app:producer")
            .unwrap_or_else(|| "<missing>".to_string())
    );
}

fn write_stale_metadata_reproducer_manifest(ctx: &TestContext, consumer_depends_on_renamed: bool) {
    let consumer_dependencies = if consumer_depends_on_renamed {
        "    dependencies:\n      agents:\n        - app:producer/RenamedAgent\n"
    } else {
        ""
    };

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-dependency-stale-provider-metadata

            environments:
              local:
                server: local

            components:
              app:producer:
                dir: app-producer
                templates: rust
                buildMergeMode: replace
                componentWasm: producer-final.wasm
                build:
                  - command: env CARGO_TARGET_DIR=target cargo build --target wasm32-wasip2
                  - command: cp target/wasm32-wasip2/debug/app_producer.wasm producer-final.wasm

              app:consumer:
                dir: app-consumer
                templates: rust
            {consumer_dependencies}    buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: env CARGO_TARGET_DIR=target cargo build --target wasm32-wasip2
                  - command: cp target/wasm32-wasip2/debug/app_consumer.wasm consumer-final.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();
}

fn remove_extracted_component_metadata(ctx: &TestContext, component_name: &str) {
    let dir = ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .file_name()
                .and_then(|file_name| file_name.to_str())
                .is_some_and(|file_name| file_name.starts_with(component_name))
            {
                fs::remove(path).unwrap();
            }
        }
    }
}

fn extracted_component_metadata_for(ctx: &TestContext, component_name: &str) -> Option<String> {
    let dir = ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|file_name| file_name.to_str())
                .is_some_and(|file_name| file_name.starts_with(component_name))
        })
        .and_then(|path| fs::read_to_string(path).ok())
}

#[test]
#[timeout("900s")]
async fn selected_dependency_guest_bridge_reextracts_rebuilt_old_provider_when_agent_moves(
    _tracing: &Tracing,
) {
    let mut ctx = TestContext::new();
    let app_name = "moved-agent-provider-repro";

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            app_name,
            flag::TEMPLATE,
            "rust",
            flag::COMPONENT_NAME,
            "app:a",
        ])
        .await;
    assert!(outputs.success_or_dump());
    ctx.cd(app_name);

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "rust",
            flag::COMPONENT_NAME,
            "app:z",
        ])
        .await;
    assert!(outputs.success_or_dump());

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "rust",
            flag::COMPONENT_NAME,
            "app:consumer",
        ])
        .await;
    assert!(outputs.success_or_dump());

    rename_rust_agent_type(&ctx, "app-a", "CounterAgent", "AlphaAgent");
    rename_rust_agent_type(&ctx, "app-consumer", "CounterAgent", "ConsumerAgent");
    write_moved_agent_reproducer_manifest(&ctx, "app:z");

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());

    rename_rust_agent_type(&ctx, "app-a", "AlphaAgent", "CounterAgent");
    rename_rust_agent_type(&ctx, "app-z", "CounterAgent", "ZedAgent");
    remove_extracted_component_metadata(&ctx, "app:z");
    write_moved_agent_reproducer_manifest(&ctx, "app:a");

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:a",
            "app:z",
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(
        outputs.success_or_dump(),
        "app:z metadata after failed rebuild: {}",
        extracted_component_metadata_for(&ctx, "app:z").unwrap_or_else(|| "<missing>".to_string())
    );
    assert!(
        ctx.cwd_path_join(
            "golem-temp/bridge-sdk/rust/internal/counter-agent-guest-client/Cargo.toml"
        )
        .exists()
    );
}

fn rename_rust_agent_type(ctx: &TestContext, component_dir: &str, from: &str, to: &str) {
    let agent = ctx.cwd_path_join(format!("{component_dir}/src/counter_agent.rs"));
    let source = fs::read_to_string(&agent)
        .unwrap()
        .replace(&format!("pub trait {from}"), &format!("pub trait {to}"))
        .replace(
            &format!("impl {from} for CounterImpl"),
            &format!("impl {to} for CounterImpl"),
        );
    fs::write_str(&agent, source).unwrap();
}

fn write_moved_agent_reproducer_manifest(ctx: &TestContext, provider_component_name: &str) {
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-dependency-moved-agent-provider

            environments:
              local:
                server: local

            components:
              app:a:
                dir: app-a
                templates: rust
                buildMergeMode: replace
                componentWasm: a-final.wasm
                build:
                  - command: env CARGO_TARGET_DIR=target cargo build --target wasm32-wasip2
                  - command: cp target/wasm32-wasip2/debug/app_a.wasm a-final.wasm

              app:z:
                dir: app-z
                templates: rust
                buildMergeMode: replace
                componentWasm: z-final.wasm
                build:
                  - command: env CARGO_TARGET_DIR=target cargo build --target wasm32-wasip2
                  - command: cp target/wasm32-wasip2/debug/app_z.wasm z-final.wasm

              app:consumer:
                dir: app-consumer
                templates: rust
                dependencies:
                  agents:
                    - {provider_component_name}/CounterAgent
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: env CARGO_TARGET_DIR=target cargo build --target wasm32-wasip2
                  - command: cp target/wasm32-wasip2/debug/app_consumer.wasm consumer-final.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();
}

#[test]
async fn selected_dependency_guest_bridge_does_not_build_unrelated_component_when_provider_is_known(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:producer", &producer_final_wasm);
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        extracted_component_metadata_dir
            .join(format!("app:producer-{producer_final_wasm_hash}.json")),
        producer_agent_types,
    )
    .unwrap();
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("unrelated")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-dependency-rust-guest-bridge-known-provider

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: producer-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: touch -t 200001010000 consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}

              app:unrelated:
                dir: unrelated
                componentWasm: unrelated-final.wasm
                build:
                  - command: "false"
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn selected_dependency_guest_bridge_does_not_build_unrelated_unknown_component_when_provider_is_selected(
    _tracing: &Tracing,
) {
    let mut ctx = TestContext::new();
    let app_name = "selected-provider-with-unrelated-unknown";

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            app_name,
            flag::TEMPLATE,
            "rust",
            flag::COMPONENT_NAME,
            "app:producer",
        ])
        .await;
    assert!(outputs.success_or_dump());
    ctx.cd(app_name);

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "rust",
            flag::COMPONENT_NAME,
            "app:consumer",
        ])
        .await;
    assert!(outputs.success_or_dump());

    rename_rust_agent_type(&ctx, "app-consumer", "CounterAgent", "ConsumerAgent");

    fs::create_dir_all(ctx.cwd_path_join("unrelated")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-dependency-rust-guest-bridge-selected-provider

            environments:
              local:
                server: local

            components:
              app:producer:
                dir: app-producer
                templates: rust
                buildMergeMode: replace
                componentWasm: producer-final.wasm
                build:
                  - command: env CARGO_TARGET_DIR=target cargo build --target wasm32-wasip2
                  - command: cp target/wasm32-wasip2/debug/app_producer.wasm producer-final.wasm

              app:consumer:
                templates: rust
                dir: app-consumer
                dependencies:
                  agents:
                    - app:producer/CounterAgent
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/counter-agent-guest-client/Cargo.toml
                  - command: env CARGO_TARGET_DIR=target cargo build --target wasm32-wasip2
                  - command: cp target/wasm32-wasip2/debug/app_consumer.wasm consumer-final.wasm

              app:unrelated:
                dir: unrelated
                componentWasm: unrelated-final.wasm
                build:
                  - command: touch ../unrelated-built
                  - command: "false"
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:producer",
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(!ctx.cwd_path_join("unrelated-built").exists());
}

#[test]
async fn selected_unresolved_dependency_does_not_build_unrelated_component_with_known_metadata(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let unrelated_final_wasm = ctx.cwd_path_join("unrelated/unrelated-final.wasm");

    fs::create_dir_all(ctx.cwd_path_join("unrelated")).unwrap();
    copy_placeholder_wasm(producer_wasm, &unrelated_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let unrelated_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:unrelated", &unrelated_final_wasm);
    write_extracted_agent_types(
        extracted_component_metadata_dir
            .join(format!("app:unrelated-{unrelated_final_wasm_hash}.json")),
        "[]",
    )
    .unwrap();

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-unresolved-dependency-known-unrelated-metadata

            environments:
              local:
                server: local

            components:
              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:missing/MissingAgent
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: cp -p {producer_wasm} consumer-final.wasm

              app:unrelated:
                dir: unrelated
                componentWasm: unrelated-final.wasm
                build:
                  - command: touch ../unrelated-built
                  - command: "false"
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(!outputs.success());
    assert!(!ctx.cwd_path_join("unrelated-built").exists());
}

#[test]
async fn selected_dependency_guest_bridge_resolves_transitive_provider_dependencies(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let base_final_wasm = ctx.cwd_path_join("base-final.wasm");
    let middle_final_wasm = ctx.cwd_path_join("middle/middle-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &base_final_wasm);

    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let extracted_agent_types = serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>();
    let base_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let middle_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let base_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:base", &base_final_wasm);
    write_extracted_agent_types(
        extracted_component_metadata_dir.join(format!("app:base-{base_final_wasm_hash}.json")),
        base_agent_types,
    )
    .unwrap();
    let middle_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:middle", &middle_final_wasm);
    let middle_extracted_component_metadata = format!("app:middle-{middle_final_wasm_hash}.json");
    write_extracted_agent_types(
        ctx.cwd_path_join("middle-agent-types.json"),
        middle_agent_types,
    )
    .unwrap();
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    for component_name in ["app:base", "app:middle", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("middle")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-dependency-explicit-provider-dependencies

            environments:
              local:
                server: local

            components:
              app:base:
                componentWasm: base-final.wasm

              app:middle:
                templates: rust
                dir: middle
                dependencies:
                  agents:
                    - app:base/BarAgent
                buildMergeMode: replace
                componentWasm: middle-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} middle-final.wasm
                  - command: touch -t 200001010000 middle-final.wasm
                  - command: cp ../middle-agent-types.json ../golem-temp/extracted-component-metadata/{middle_extracted_component_metadata}

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:middle/FooAgent
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: touch -t 200001010000 consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn dependency_guest_bridge_gen_bridge_step_includes_selected_dependencies(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_rust.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: dependency-rust-guest-bridge-gen-bridge-step

            environments:
              local:
                server: local

            components:
              app:producer:
                templates: rust
                buildMergeMode: replace
                componentWasm: producer-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, "app:consumer", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
    assert!(!ctx.cwd_path_join("consumer/consumer-final.wasm").exists());
    std::fs::remove_file(&producer_final_wasm).unwrap();
    let outputs = ctx
        .cli([cmd::BUILD, "app:consumer", flag::STEP, "gen-bridge"])
        .await;
    assert!(!outputs.success());
    assert!(outputs.stdout_contains("Build requires existing file"));
}

#[test]
async fn dependency_guest_bridge_includes_producers_that_also_consume_guest_bridge(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    seed_empty_component(&ctx, "app:consumer", "consumer/consumer-final.wasm");
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let base_final_wasm = ctx.cwd_path_join("base-final.wasm");
    let middle_final_wasm = ctx.cwd_path_join("middle/middle-final.wasm");

    copy_placeholder_wasm(producer_wasm, &base_final_wasm);

    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let extracted_agent_types = serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>();

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let base_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:base", &base_final_wasm);
    let base_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        extracted_component_metadata_dir.join(format!("app:base-{base_final_wasm_hash}.json")),
        &base_agent_types,
    )
    .unwrap();

    let middle_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:middle", &middle_final_wasm);
    let middle_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let middle_extracted_component_metadata =
        format!("golem-temp/extracted-component-metadata/app:middle-{middle_final_wasm_hash}.json");
    write_extracted_agent_types(
        ctx.cwd_path_join(&middle_extracted_component_metadata),
        &middle_agent_types,
    )
    .unwrap();
    for component_name in ["app:base", "app:middle"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("middle")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: dependency-rust-guest-bridge-transitive-producer

            environments:
              local:
                server: local

            components:
              app:base:
                componentWasm: base-final.wasm

              app:middle:
                dir: middle
                dependencies:
                  agents:
                    - app:base/BarAgent
                componentWasm: middle-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} middle-final.wasm
                  - command: touch -t 200001010000 middle-final.wasm
                  - command: touch ../{middle_extracted_component_metadata}

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:base/BarAgent
                    - app:middle/FooAgent
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer-final.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn dependency_guest_bridge_uses_manifest_dependencies_for_rust_consumers(_tracing: &Tracing) {
    let ctx = TestContext::new();
    seed_empty_component(&ctx, "app:consumer", "consumer/consumer-final.wasm");
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let base_final_wasm = ctx.cwd_path_join("base-final.wasm");
    let middle_final_wasm = ctx.cwd_path_join("middle/middle-final.wasm");

    copy_placeholder_wasm(producer_wasm, &base_final_wasm);

    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let extracted_agent_types = serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>();

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let base_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:base", &base_final_wasm);
    let base_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        extracted_component_metadata_dir.join(format!("app:base-{base_final_wasm_hash}.json")),
        &base_agent_types,
    )
    .unwrap();

    let middle_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:middle", &middle_final_wasm);
    let middle_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let middle_extracted_component_metadata =
        format!("golem-temp/extracted-component-metadata/app:middle-{middle_final_wasm_hash}.json");
    write_extracted_agent_types(
        ctx.cwd_path_join(&middle_extracted_component_metadata),
        &middle_agent_types,
    )
    .unwrap();
    for component_name in ["app:base", "app:middle"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("middle/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("middle/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "middle"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("middle/src/lib.rs"), "").unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            foo-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: dependency-rust-guest-bridge-rust-consumer

            environments:
              local:
                server: local

            components:
              app:base:
                componentWasm: base-final.wasm

              app:middle:
                templates: rust
                dir: middle
                dependencies:
                  agents:
                    - app:base/BarAgent
                buildMergeMode: replace
                componentWasm: middle-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                  - command: cp -p {producer_wasm} middle-final.wasm
                  - command: touch -t 200001010000 middle-final.wasm
                  - command: touch ../{middle_extracted_component_metadata}

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:middle/FooAgent
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                  - command: cp -p {producer_wasm} consumer-final.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn selected_dependency_guest_bridge_uses_transitive_manifest_dependencies(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    seed_empty_component(&ctx, "app:consumer", "consumer/consumer-final.wasm");
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let base_final_wasm = ctx.cwd_path_join("base-final.wasm");
    let middle_final_wasm = ctx.cwd_path_join("middle/middle-final.wasm");

    copy_placeholder_wasm(producer_wasm, &base_final_wasm);

    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let extracted_agent_types = serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>();

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let base_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:base", &base_final_wasm);
    let base_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        extracted_component_metadata_dir.join(format!("app:base-{base_final_wasm_hash}.json")),
        &base_agent_types,
    )
    .unwrap();

    let middle_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:middle", &middle_final_wasm);
    let middle_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let middle_extracted_component_metadata =
        format!("golem-temp/extracted-component-metadata/app:middle-{middle_final_wasm_hash}.json");
    write_extracted_agent_types(
        ctx.cwd_path_join(&middle_extracted_component_metadata),
        &middle_agent_types,
    )
    .unwrap();
    for component_name in ["app:base", "app:middle"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("middle/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("middle/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "middle"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("middle/src/lib.rs"), "").unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            foo-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-dependency-rust-guest-bridge-transitive-cargo

            environments:
              local:
                server: local

            components:
              app:base:
                componentWasm: base-final.wasm

              app:middle:
                templates: rust
                dir: middle
                dependencies:
                  agents:
                    - app:base/BarAgent
                buildMergeMode: replace
                componentWasm: middle-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                  - command: cp -p {producer_wasm} middle-final.wasm
                  - command: touch -t 200001010000 middle-final.wasm
                  - command: touch ../{middle_extracted_component_metadata}

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:middle/FooAgent
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                  - command: cp -p {producer_wasm} consumer-final.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn selected_dependency_guest_bridge_only_generates_for_rust_dependency_paths(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let rust_producer_final_wasm = ctx.cwd_path_join("rust-producer-final.wasm");
    let ts_producer_final_wasm = ctx.cwd_path_join("ts-producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &rust_producer_final_wasm);
    copy_placeholder_wasm(producer_wasm, &ts_producer_final_wasm);

    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let extracted_agent_types = serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>();

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let rust_producer_final_wasm_hash = extracted_component_metadata_path_hash(
        &ctx,
        "app:rust-producer",
        &rust_producer_final_wasm,
    );
    let rust_producer_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        extracted_component_metadata_dir.join(format!(
            "app:rust-producer-{rust_producer_final_wasm_hash}.json"
        )),
        &rust_producer_agent_types,
    )
    .unwrap();

    let ts_producer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:ts-producer", &ts_producer_final_wasm);
    let ts_producer_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        extracted_component_metadata_dir.join(format!(
            "app:ts-producer-{ts_producer_final_wasm_hash}.json"
        )),
        &ts_producer_agent_types,
    )
    .unwrap();
    for component_name in [
        "app:rust-producer",
        "app:ts-producer",
        "app:rust-consumer",
        "app:ts-consumer",
    ] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("rust-consumer")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("ts-consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    let rust_consumer_final_wasm = ctx.cwd_path_join("rust-consumer/rust-consumer-final.wasm");
    let rust_consumer_final_wasm_hash = extracted_component_metadata_path_hash(
        &ctx,
        "app:rust-consumer",
        &rust_consumer_final_wasm,
    );
    let rust_consumer_extracted_component_metadata =
        format!("app:rust-consumer-{rust_consumer_final_wasm_hash}.json");
    let ts_consumer_final_wasm = ctx.cwd_path_join("ts-consumer/ts-consumer-final.wasm");
    let ts_consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:ts-consumer", &ts_consumer_final_wasm);
    let ts_consumer_extracted_component_metadata =
        format!("app:ts-consumer-{ts_consumer_final_wasm_hash}.json");

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-dependency-rust-guest-bridge-disjoint-dependencies

            environments:
              local:
                server: local

            components:
              app:rust-producer:
                componentWasm: rust-producer-final.wasm

              app:ts-producer:
                componentWasm: ts-producer-final.wasm

              app:rust-consumer:
                templates: rust
                dir: rust-consumer
                dependencies:
                  agents:
                    - app:rust-producer/BarAgent
                buildMergeMode: replace
                componentWasm: rust-consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} rust-consumer-final.wasm
                  - command: touch -t 200001010000 rust-consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{rust_consumer_extracted_component_metadata}

              app:ts-consumer:
                templates: ts
                dir: ts-consumer
                dependencies:
                  agents:
                    - app:ts-producer/FooAgent
                buildMergeMode: replace
                componentWasm: ts-consumer-final.wasm
                build:
                  - command: cp -p {producer_wasm} ts-consumer-final.wasm
                  - command: touch -t 200001010000 ts-consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{ts_consumer_extracted_component_metadata}
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:rust-consumer",
            "app:ts-consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
    assert!(
        !ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn selected_typed_dependency_guest_bridge_does_not_build_unselected_components(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let extracted_agent_types = serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>();

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let producer_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("unselected")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("unselected/unselected-final.wasm"),
        "not wasm",
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-typed-dependency-does-not-build-unselected

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: producer-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: touch -t 200001010000 consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}

              app:unselected:
                dir: unselected
                buildMergeMode: replace
                componentWasm: unselected-final.wasm
                build:
                  - command: "false"
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn selected_typed_dependency_guest_bridge_discovers_prebuilt_provider_metadata(
    _tracing: &Tracing,
) {
    let app_name = "selected-typed-dependency-discovers-prebuilt-provider";
    let mut ctx = TestContext::new();

    fs::create_dir_all(ctx.cwd_path_join(app_name)).unwrap();
    ctx.cd(app_name);

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "rust",
            flag::COMPONENT_NAME,
            "app:provider",
        ])
        .await;
    assert!(outputs.success_or_dump());

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: app

            environments:
              local:
                server: local

            components:
              app:provider:
                dir: ""
                templates: rust
                buildMergeMode: replace
                componentWasm: provider-final.wasm
                build:
                  - command: cargo build --target wasm32-wasip2 --target-dir target
                  - command: cp target/wasm32-wasip2/debug/app_provider.wasm provider-final.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, "app:provider", flag::STEP, "build"])
        .await;
    assert!(outputs.success_or_dump());

    let _ = std::fs::remove_dir_all(ctx.cwd_path_join("golem-temp/extracted-component-metadata"));

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"
        "#},
    )
    .unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();

    let consumer_wasm = placeholder_component_wasm(&ctx);
    let consumer_wasm = consumer_wasm.to_str().unwrap();
    let consumer_component_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");
    copy_placeholder_wasm(consumer_wasm, &consumer_component_wasm);
    seed_extracted_metadata(&ctx, "app:consumer", &consumer_component_wasm, "[]");
    seed_extraction_marker(&ctx, "app:consumer");

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: app

            environments:
              local:
                server: local

            components:
              app:provider:
                dir: ""
                templates: rust
                componentWasm: provider-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:provider/CounterAgent
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/counter-agent-guest-client/Cargo.toml
                  - command: cp -p {consumer_wasm} consumer-final.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn selected_typed_dependency_guest_bridge_includes_provider_dependencies(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let component_wasm = placeholder_component_wasm(&ctx);
    let component_wasm = component_wasm.to_str().unwrap();
    let seed_final_wasm = ctx.cwd_path_join("seed-final.wasm");
    let middle_final_wasm = ctx.cwd_path_join("middle/middle-final.wasm");

    copy_placeholder_wasm(component_wasm, &seed_final_wasm);
    fs::create_dir_all(ctx.cwd_path_join("middle")).unwrap();
    copy_placeholder_wasm(component_wasm, &middle_final_wasm);

    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let extracted_agent_types = serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>();

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();

    let seed_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:seed", &seed_final_wasm);
    let seed_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        extracted_component_metadata_dir.join(format!("app:seed-{seed_final_wasm_hash}.json")),
        &seed_agent_types,
    )
    .unwrap();

    let middle_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:middle", &middle_final_wasm);
    let middle_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let middle_extracted_component_metadata = format!("app:middle-{middle_final_wasm_hash}.json");
    write_extracted_agent_types(
        extracted_component_metadata_dir.join(&middle_extracted_component_metadata),
        &middle_agent_types,
    )
    .unwrap();
    for component_name in ["app:seed", "app:middle", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    write_extracted_agent_types(
        ctx.cwd_path_join("middle-agent-types.json"),
        &middle_agent_types,
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-typed-dependency-provider-dependencies

            environments:
              local:
                server: local

            components:
              app:seed:
                componentWasm: seed-final.wasm

              app:middle:
                templates: rust
                dir: middle
                dependencies:
                  agents:
                    - app:seed/FooAgent
                buildMergeMode: replace
                componentWasm: middle-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client/Cargo.toml
                  - command: cp -p {component_wasm} middle-final.wasm
                  - command: touch -t 200001010000 middle-final.wasm
                  - command: cp ../middle-agent-types.json ../golem-temp/extracted-component-metadata/{middle_extracted_component_metadata}

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:middle/BarAgent
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {component_wasm} consumer-final.wasm
                  - command: touch -t 200001010000 consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn selected_explicit_guest_bridge_uses_transitive_manifest_dependencies(_tracing: &Tracing) {
    let ctx = TestContext::new();
    seed_empty_component(&ctx, "app:consumer", "consumer/consumer-final.wasm");
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let base_final_wasm = ctx.cwd_path_join("base-final.wasm");
    let middle_final_wasm = ctx.cwd_path_join("middle/middle-final.wasm");

    copy_placeholder_wasm(producer_wasm, &base_final_wasm);

    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let extracted_agent_types = serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>();

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let base_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:base", &base_final_wasm);
    let base_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        extracted_component_metadata_dir.join(format!("app:base-{base_final_wasm_hash}.json")),
        &base_agent_types,
    )
    .unwrap();
    let middle_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:middle", &middle_final_wasm);
    let middle_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        extracted_component_metadata_dir.join(format!("app:middle-{middle_final_wasm_hash}.json")),
        &middle_agent_types,
    )
    .unwrap();
    let middle_extracted_component_metadata = format!("app:middle-{middle_final_wasm_hash}.json");
    write_extracted_agent_types(
        ctx.cwd_path_join("middle-agent-types.json"),
        middle_agent_types,
    )
    .unwrap();
    for component_name in ["app:base", "app:middle"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("middle/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("middle/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "middle"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("middle/src/lib.rs"), "").unwrap();
    fs::write_str(ctx.cwd_path_join("middle/package.json"), "{}\n").unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-explicit-rust-guest-bridge-transitive

            environments:
              local:
                server: local

            components:
              app:base:
                componentWasm: base-final.wasm

              app:middle:
                templates: rust
                dir: middle
                dependencies:
                  agents:
                    - app:base/BarAgent
                buildMergeMode: replace
                componentWasm: middle-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                  - command: cp -p {producer_wasm} middle-final.wasm
                  - command: touch -t 200001010000 middle-final.wasm
                  - command: cp ../middle-agent-types.json ../golem-temp/extracted-component-metadata/{middle_extracted_component_metadata}

              app:consumer:
                dir: consumer
                dependencies:
                  agents:
                    - app:middle/FooAgent
                componentWasm: consumer-final.wasm
                build:
                  - command: cp -p {producer_wasm} consumer-final.wasm

            bridge:
              rust:
                internal:
                  agents: app:base
                  outputDir: golem-temp/bridge-sdk/rust/internal
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn selected_explicit_guest_bridge_ignores_matcher_outside_effective_dependencies(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-explicit-rust-guest-bridge-unrelated

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: producer-final.wasm

              app:consumer:
                dir: consumer
                componentWasm: consumer-final.wasm
                build:
                  - command: cp -p {producer_wasm} consumer-final.wasm

            bridge:
              rust:
                internal:
                  agents: app:producer
                  outputDir: bridge/rust-guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        !ctx.cwd_path_join("bridge/rust-guest/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn selected_dependency_guest_bridge_does_not_expand_explicit_guest_bridge_scope(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let provider_final_wasm = ctx.cwd_path_join("provider/provider-final.wasm");
    let unrelated_final_wasm = ctx.cwd_path_join("unrelated/unrelated-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    fs::create_dir_all(ctx.cwd_path_join("provider")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("unrelated")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("golem-temp/extracted-component-metadata")).unwrap();

    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let extracted_agent_types = serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>();
    let provider_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let unrelated_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();

    let provider_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:provider", &provider_final_wasm);
    let provider_extracted_component_metadata =
        format!("app:provider-{provider_final_wasm_hash}.json");
    let unrelated_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:unrelated", &unrelated_final_wasm);
    let unrelated_extracted_component_metadata =
        format!("app:unrelated-{unrelated_final_wasm_hash}.json");
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");

    write_extracted_agent_types(
        ctx.cwd_path_join("provider-agent-types.json"),
        provider_agent_types,
    )
    .unwrap();
    write_extracted_agent_types(
        ctx.cwd_path_join("unrelated-agent-types.json"),
        unrelated_agent_types,
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    for component_name in ["app:provider", "app:unrelated", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-dependency-explicit-provider-scope

            environments:
              local:
                server: local

            components:
              app:provider:
                dir: provider
                buildMergeMode: replace
                componentWasm: provider-final.wasm
                build:
                  - command: cp -p {producer_wasm} provider-final.wasm
                  - command: touch -t 200001010000 provider-final.wasm
                  - command: cp ../provider-agent-types.json ../golem-temp/extracted-component-metadata/{provider_extracted_component_metadata}

              app:unrelated:
                dir: unrelated
                buildMergeMode: replace
                componentWasm: unrelated-final.wasm
                build:
                  - command: cp -p {producer_wasm} unrelated-final.wasm
                  - command: touch -t 200001010000 unrelated-final.wasm
                  - command: cp ../unrelated-agent-types.json ../golem-temp/extracted-component-metadata/{unrelated_extracted_component_metadata}

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:provider/BarAgent
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: touch -t 200001010000 consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}

            bridge:
              rust:
                internal:
                  agents: app:unrelated
                  outputDir: bridge/rust-guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
    assert!(
        !ctx.cwd_path_join("bridge/rust-guest/foo-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn selected_dependency_provider_agent_type_does_not_satisfy_explicit_guest_matcher(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let provider_final_wasm = ctx.cwd_path_join("provider/provider-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    fs::create_dir_all(ctx.cwd_path_join("provider")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("golem-temp/extracted-component-metadata")).unwrap();

    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let provider_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();

    let provider_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:provider", &provider_final_wasm);
    let provider_extracted_component_metadata =
        format!("app:provider-{provider_final_wasm_hash}.json");
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");

    write_extracted_agent_types(
        ctx.cwd_path_join("provider-agent-types.json"),
        provider_agent_types,
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    for component_name in ["app:provider", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: selected-dependency-agent-type-explicit-scope

            environments:
              local:
                server: local

            components:
              app:provider:
                dir: provider
                buildMergeMode: replace
                componentWasm: provider-final.wasm
                build:
                  - command: cp -p {producer_wasm} provider-final.wasm
                  - command: touch -t 200001010000 provider-final.wasm
                  - command: cp ../provider-agent-types.json ../golem-temp/extracted-component-metadata/{provider_extracted_component_metadata}

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:provider/FooAgent
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: test -f ../golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: touch -t 200001010000 consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}

            bridge:
              rust:
                internal:
                  agents: FooAgent
                  outputDir: bridge/rust-guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:consumer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(!outputs.success_or_dump());
    assert!(outputs.stdout_contains(
        "The following agent matchers were not found during Rust guest bridge SDK generation: FooAgent"
    ));
}

#[test]
async fn dependency_guest_bridge_does_not_infer_rust_guest_target_from_cargo_files(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    seed_empty_component(&ctx, "app:consumer", "consumer/consumer-final.wasm");
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/package.json"), "{}\n").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: dependency-rust-guest-bridge-no-cargo-inference

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: producer-final.wasm

              app:consumer:
                templates: ts
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: cp -p {producer_wasm} consumer-final.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        !ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn dependency_guest_bridge_ignores_unselected_manifest_guest_targets(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();

    fs::create_dir_all(ctx.cwd_path_join("prebuilt/bar-agent-guest-client")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("prebuilt/bar-agent-guest-client/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "bar-agent-guest-client"
            version = "0.1.0"
            edition = "2021"
        "#},
    )
    .unwrap();

    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar-agent-guest-client = { path = "../prebuilt/bar-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: dependency-rust-guest-bridge-unselected-target

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: producer-final.wasm

              app:consumer:
                dir: consumer
                componentWasm: consumer-final.wasm
                build:
                  - command: test -f ../prebuilt/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer-final.wasm

            bridge:
              rust:
                internal:
                  agents: app:producer
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, "app:consumer", flag::STEP, "build"])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn dependency_guest_bridge_external_bridge_does_not_block_prebuilt_guest_client_build(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    seed_empty_component(&ctx, "app:consumer", "consumer/consumer-final.wasm");
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();

    copy_placeholder_wasm(producer_wasm, ctx.cwd_path_join("producer-final.wasm"));

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::create_dir_all(ctx.cwd_path_join("prebuilt/bar-agent-guest-client")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("prebuilt/bar-agent-guest-client/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "bar-agent-guest-client"
            version = "0.1.0"
            edition = "2021"
        "#},
    )
    .unwrap();

    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar-agent-guest-client = { path = "../prebuilt/bar-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: external-bridge-with-prebuilt-guest-client

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: producer-final.wasm

              app:consumer:
                dir: consumer
                componentWasm: consumer-final.wasm
                build:
                  - command: test -f ../prebuilt/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} consumer-final.wasm

            bridge:
              rust:
                external:
                  agents: app:producer
                  outputDir: bridge/external
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn dependency_guest_bridge_builds_rust_consumers_after_post_build_guest_clients(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    seed_empty_component(&ctx, "app:middle", "middle/middle-final.wasm");
    seed_empty_component(&ctx, "app:consumer", "consumer/consumer-final.wasm");
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let seed_final_wasm = ctx.cwd_path_join("seed-final.wasm");
    let base_final_wasm = ctx.cwd_path_join("base/base-final.wasm");

    copy_placeholder_wasm(producer_wasm, &seed_final_wasm);

    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let extracted_agent_types = serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>();

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let seed_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:seed", &seed_final_wasm);
    let seed_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        extracted_component_metadata_dir.join(format!("app:seed-{seed_final_wasm_hash}.json")),
        &seed_agent_types,
    )
    .unwrap();

    let base_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:base", &base_final_wasm);
    let base_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let base_extracted_component_metadata =
        format!("golem-temp/extracted-component-metadata/app:base-{base_final_wasm_hash}.json");
    write_extracted_agent_types(
        ctx.cwd_path_join(&base_extracted_component_metadata),
        &base_agent_types,
    )
    .unwrap();
    for component_name in ["app:seed", "app:base"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("base/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("base/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "base"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("base/src/lib.rs"), "").unwrap();
    fs::create_dir_all(ctx.cwd_path_join("middle/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("middle/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "middle"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            foo-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("middle/src/lib.rs"), "").unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            foo-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: dependency-rust-guest-bridge-rust-post-build-consumer

            environments:
              local:
                server: local

            components:
              app:seed:
                componentWasm: seed-final.wasm

              app:base:
                templates: rust
                dir: base
                dependencies:
                  agents:
                    - app:seed/BarAgent
                buildMergeMode: replace
                componentWasm: base-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                  - command: cp -p {producer_wasm} base-final.wasm
                  - command: touch -t 200001010000 base-final.wasm
                  - command: touch ../{base_extracted_component_metadata}

              app:middle:
                templates: rust
                dir: middle
                dependencies:
                  agents:
                    - app:base/FooAgent
                buildMergeMode: replace
                componentWasm: middle-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                  - command: cp -p {producer_wasm} middle-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:base/FooAgent
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                  - command: cp -p {producer_wasm} consumer-final.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn dependency_guest_bridge_waits_for_unseeded_producer_consumers(_tracing: &Tracing) {
    let ctx = TestContext::new();
    seed_empty_component(&ctx, "app:consumer", "consumer/consumer-final.wasm");
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let seed_final_wasm = ctx.cwd_path_join("seed-final.wasm");
    let base_final_wasm = ctx.cwd_path_join("base/base-final.wasm");

    copy_placeholder_wasm(producer_wasm, &seed_final_wasm);

    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let extracted_agent_types = serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>();

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let seed_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:seed", &seed_final_wasm);
    let seed_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        extracted_component_metadata_dir.join(format!("app:seed-{seed_final_wasm_hash}.json")),
        &seed_agent_types,
    )
    .unwrap();

    let base_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:base", &base_final_wasm);
    let base_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        ctx.cwd_path_join("base-agent-types.json"),
        &base_agent_types,
    )
    .unwrap();
    let base_extracted_component_metadata =
        format!("golem-temp/extracted-component-metadata/app:base-{base_final_wasm_hash}.json");
    for component_name in ["app:seed", "app:base"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("base/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("base/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "base"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("base/src/lib.rs"), "").unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            foo-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: dependency-rust-guest-bridge-unseeded-producer-consumer

            environments:
              local:
                server: local

            components:
              app:seed:
                componentWasm: seed-final.wasm

              app:base:
                templates: rust
                dir: base
                dependencies:
                  agents:
                    - app:seed/BarAgent
                buildMergeMode: replace
                componentWasm: base-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                  - command: cp -p {producer_wasm} base-final.wasm
                  - command: touch -t 200001010000 base-final.wasm
                  - command: cp ../base-agent-types.json ../{base_extracted_component_metadata}

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:base/FooAgent
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                  - command: cp -p {producer_wasm} consumer-final.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn dependency_guest_bridge_counts_explicit_pre_build_clients_when_scheduling_producer_consumers(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    seed_empty_component(&ctx, "app:consumer", "consumer/consumer-final.wasm");
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let seed_final_wasm = ctx.cwd_path_join("seed-final.wasm");
    let base_final_wasm = ctx.cwd_path_join("base/base-final.wasm");

    copy_placeholder_wasm(producer_wasm, &seed_final_wasm);

    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let extracted_agent_types = serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>();

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let seed_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:seed", &seed_final_wasm);
    let seed_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        extracted_component_metadata_dir.join(format!("app:seed-{seed_final_wasm_hash}.json")),
        &seed_agent_types,
    )
    .unwrap();

    let base_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:base", &base_final_wasm);
    let base_agent_types = serde_json::to_string(
        &extracted_agent_types
            .iter()
            .filter(|agent_type| agent_type["type_name"] == "FooAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    write_extracted_agent_types(
        ctx.cwd_path_join("base-agent-types.json"),
        &base_agent_types,
    )
    .unwrap();
    let base_extracted_component_metadata =
        format!("golem-temp/extracted-component-metadata/app:base-{base_final_wasm_hash}.json");
    for component_name in ["app:seed", "app:base"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("base/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("base/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "base"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("base/src/lib.rs"), "").unwrap();
    fs::write_str(ctx.cwd_path_join("base/package.json"), "{}\n").unwrap();

    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            foo-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: dependency-rust-guest-bridge-explicit-pre-build-producer-consumer

            environments:
              local:
                server: local

            components:
              app:seed:
                componentWasm: seed-final.wasm

              app:base:
                templates: rust
                dir: base
                dependencies:
                  agents:
                    - app:seed/BarAgent
                buildMergeMode: replace
                componentWasm: base-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                  - command: cp -p {producer_wasm} base-final.wasm
                  - command: touch -t 200001010000 base-final.wasm
                  - command: cp ../base-agent-types.json ../{base_extracted_component_metadata}

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:base/FooAgent
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                  - command: cp -p {producer_wasm} consumer-final.wasm

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: golem-temp/bridge-sdk/rust/internal
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/foo-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn dependency_guest_bridge_build_targets_do_not_make_component_require_guest_bridge(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer/producer-final.wasm");

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let producer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:producer", &producer_final_wasm);
    let producer_extracted_component_metadata = format!(
        "golem-temp/extracted-component-metadata/app:producer-{producer_final_wasm_hash}.json"
    );
    write_extracted_agent_types(
        ctx.cwd_path_join(&producer_extracted_component_metadata),
        fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    )
    .unwrap();
    seed_extraction_marker(&ctx, "app:producer");

    fs::create_dir_all(ctx.cwd_path_join("producer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: build-target-is-not-guest-bridge-input

            environments:
              local:
                server: local

            components:
              app:producer:
                dir: producer
                componentWasm: producer-final.wasm
                build:
                  - command: cp -p {producer_wasm} producer-final.wasm
                    targets:
                      - ../bridge/rust-guest/bar-agent-guest-client/Cargo.toml
                  - command: cp -p {producer_wasm} producer-final.wasm
                  - command: touch ../{producer_extracted_component_metadata}
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        !ctx.cwd_path_join("bridge/rust-guest/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn rust_cargo_path_guest_bridge_dependency_waits_for_guest_bridge_sdks(_tracing: &Tracing) {
    let ctx = TestContext::new();
    seed_empty_component(&ctx, "app:consumer", "consumer/consumer-final.wasm");
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar-agent-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: rust-cargo-path-guest-bridge-dependency

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: producer-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                    sources:
                      - Cargo.toml
                      - src
                    targets:
                      - consumer-final.wasm
                  - command: cp -p {producer_wasm} consumer-final.wasm

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: bridge
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
    assert!(
        ctx.cwd_path_join("bridge/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn rust_workspace_cargo_path_guest_bridge_dependency_waits_for_guest_bridge_sdks(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    seed_empty_component(&ctx, "app:consumer", "consumer/consumer-final.wasm");
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::write_str(
        ctx.cwd_path_join("Cargo.toml"),
        indoc! {r#"
            [workspace]
            members = ["consumer"]
            resolver = "2"

            [workspace.dependencies]
            bar = { package = "bar-agent-guest-client", path = "golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client" }
        "#},
    )
    .unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            bar = { workspace = true }
        "#},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("consumer/src/lib.rs"), "").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: rust-workspace-cargo-path-guest-bridge-dependency

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: producer-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:producer/BarAgent
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: cargo metadata --format-version=1
                    sources:
                      - Cargo.toml
                      - src
                    targets:
                      - consumer-final.wasm
                  - command: cp -p {producer_wasm} consumer-final.wasm

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: bridge
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn rust_no_build_producer_generates_guest_bridge_before_consumer_build(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);
    fs::write_str(
        ctx.cwd_path_join("Cargo.toml"),
        indoc! {r#"
            [package]
            name = "prebuilt-rust-producer"
            version = "0.0.1"
            edition = "2021"
        "#},
    )
    .unwrap();

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    );
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: rust-no-build-producer-guest-bridge-order

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: producer-final.wasm

              app:consumer:
                dir: consumer
                componentWasm: consumer-final.wasm
                build:
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: touch -t 200001010000 consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: bridge/rust-guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("bridge/rust-guest/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn custom_unknown_language_build_producer_generates_guest_bridge(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_dir = ctx.cwd_path_join("producer");
    let producer_final_wasm = producer_dir.join("producer-final.wasm");

    fs::create_dir_all(&producer_dir).unwrap();
    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: custom-unknown-language-guest-bridge-source

            environments:
              local:
                server: local

            components:
              app:producer:
                dir: producer
                componentWasm: producer-final.wasm
                build:
                  - command: cp -p {producer_wasm} producer-final.wasm

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: bridge/rust-guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("bridge/rust-guest/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn custom_unknown_language_build_consumer_waits_for_custom_guest_bridge_output_dir(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    );
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: custom-unknown-language-custom-guest-output-dir

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: producer-final.wasm

              app:consumer:
                dir: consumer
                componentWasm: consumer-final.wasm
                build:
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: touch -t 200001010000 consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: sdk
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("sdk/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn rust_guest_bridge_choreography_allows_metadata_before_later_builds(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let component_wasm = placeholder_component_wasm(&ctx);
    let component_wasm = component_wasm.to_str().unwrap();

    fs::create_dir_all(ctx.cwd_path_join("a")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("b")).unwrap();
    fs::write_str(ctx.cwd_path_join("a/package.json"), "{}").unwrap();
    fs::write_str(ctx.cwd_path_join("b/package.json"), "{}").unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: rust-guest-step-order

            environments:
              local:
                server: local

            components:
              app:a:
                dir: a
                componentWasm: a-final.wasm
                build:
                  - command: cp -p {component_wasm} a-final.wasm

              app:b:
                dir: b
                componentWasm: b-final.wasm
                build:
                  - command: test -f ../a/a-final.wasm
                  - command: cp -p {component_wasm} b-final.wasm

            bridge:
              rust:
                internal:
                  agents: app:a
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx.cli([cmd::BUILD, flag::STEP, "build"]).await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn rust_template_no_build_producer_generates_guest_bridge_before_consumer_build(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    );
    let consumer_final_wasm_hash =
        extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
    let consumer_extracted_component_metadata =
        format!("app:consumer-{consumer_final_wasm_hash}.json");
    for component_name in ["app:producer", "app:consumer"] {
        seed_extraction_marker(&ctx, component_name);
    }

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("empty-metadata.json"),
        extracted_metadata_json("[]"),
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: rust-template-no-build-producer-guest-bridge-order

            environments:
              local:
                server: local

            components:
              app:producer:
                templates: rust
                buildMergeMode: replace
                build: []
                componentWasm: producer-final.wasm

              app:consumer:
                dir: consumer
                componentWasm: consumer-final.wasm
                build:
                  - command: cp -p {producer_wasm} consumer-final.wasm
                  - command: touch -t 200001010000 consumer-final.wasm
                  - command: cp ../empty-metadata.json ../golem-temp/extracted-component-metadata/{consumer_extracted_component_metadata}

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: bridge/rust-guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("bridge/rust-guest/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn rust_build_that_does_not_use_guest_bridge_can_generate_own_guest_bridge(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: rust-self-guest-bridge-after-build

            environments:
              local:
                server: local

            components:
              app:producer:
                templates: rust
                buildMergeMode: replace
                componentWasm: producer-final.wasm
                build:
                  - command: cp -p {producer_wasm} producer-final.wasm
                  - command: touch -t 200001010000 producer-final.wasm

            bridge:
              rust:
                internal:
                  agents: BarAgent
                  outputDir: bridge/rust-guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn guest_bridge_output_dir_overlapping_other_bridge_output_dir_is_rejected_before_generation(
    _tracing: &Tracing,
) {
    struct Case {
        name: &'static str,
        external: Option<(&'static str, Option<&'static str>)>,
        repl: bool,
        guest_output_dir: &'static str,
        consumer_is_built: bool,
        expected_error: &'static str,
    }
    const EXTERNAL_BAR_AGENT_OVERLAP: &str =
        "Bridge SDK target output directories overlap: Rust for BarAgent resolves to";
    const EXTERNAL_FOO_AGENT_OVERLAP: &str =
        "Bridge SDK target output directories overlap: Rust for FooAgent resolves to";
    const REPL_OVERLAP: &str = "for BarAgent may overlap unresolved REPL bridge target at";

    let cases = [
        Case {
            name: "external bridge output dir",
            external: Some(("BarAgent", Some("bridge"))),
            repl: false,
            guest_output_dir: "bridge/bar-agent-client",
            consumer_is_built: false,
            expected_error: EXTERNAL_BAR_AGENT_OVERLAP,
        },
        Case {
            name: "default external bridge output dir",
            external: Some(("BarAgent", None)),
            repl: false,
            guest_output_dir: "golem-temp/bridge-sdk/rust/bar-agent-client",
            consumer_is_built: false,
            expected_error: EXTERNAL_BAR_AGENT_OVERLAP,
        },
        Case {
            name: "REPL bridge output dir",
            external: None,
            repl: true,
            guest_output_dir: "golem-temp/repl/rust/bridge-sdk/bar-agent-client",
            consumer_is_built: false,
            expected_error: REPL_OVERLAP,
        },
        Case {
            name: "REPL bridge output dir of a different agent",
            external: None,
            repl: true,
            guest_output_dir: "golem-temp/repl/rust/bridge-sdk/foo-agent-client",
            consumer_is_built: false,
            expected_error: REPL_OVERLAP,
        },
        Case {
            name: "REPL bridge output dir of a different build-produced agent",
            external: None,
            repl: true,
            guest_output_dir: "golem-temp/repl/rust/bridge-sdk/foo-agent-client",
            consumer_is_built: true,
            expected_error: REPL_OVERLAP,
        },
        Case {
            name: "external bridge output dir of a Rust consumer",
            external: Some((
                "app:consumer",
                Some("bridge/bar-agent-client/bar-agent-guest-client"),
            )),
            repl: false,
            guest_output_dir: "bridge/bar-agent-client",
            consumer_is_built: false,
            expected_error: EXTERNAL_FOO_AGENT_OVERLAP,
        },
        Case {
            name: "external bridge output dir of a build-produced Rust consumer",
            external: Some((
                "app:consumer",
                Some("bridge/bar-agent-client/bar-agent-guest-client"),
            )),
            repl: false,
            guest_output_dir: "bridge/bar-agent-client",
            consumer_is_built: true,
            expected_error: EXTERNAL_FOO_AGENT_OVERLAP,
        },
    ];

    for case in cases {
        let ctx = TestContext::new();
        let producer_wasm = placeholder_component_wasm(&ctx);
        let producer_wasm = producer_wasm.to_str().unwrap();
        let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
        let consumer_final_wasm = ctx.cwd_path_join("consumer-final.wasm");

        copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

        let extracted_component_metadata_dir =
            ctx.cwd_path_join("golem-temp/extracted-component-metadata");
        fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
        let extracted_agent_types = fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap();
        let agent_types = |type_name: &str| {
            serde_json::to_string(
                &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
                    .unwrap()
                    .into_iter()
                    .filter(|agent_type| agent_type["type_name"] == type_name)
                    .collect::<Vec<_>>(),
            )
            .unwrap()
        };
        seed_extracted_metadata(
            &ctx,
            "app:producer",
            &producer_final_wasm,
            &agent_types("BarAgent"),
        );

        let consumer_final_wasm_hash =
            extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
        let consumer_extracted_component_metadata = format!(
            "golem-temp/extracted-component-metadata/app:consumer-{consumer_final_wasm_hash}.json"
        );
        let write_consumer_metadata = if case.consumer_is_built {
            write_extracted_agent_types(
                ctx.cwd_path_join("consumer-agent-types.json"),
                agent_types("FooAgent"),
            )
            .unwrap();
            format!("cp consumer-agent-types.json {consumer_extracted_component_metadata}")
        } else {
            copy_placeholder_wasm(producer_wasm, &consumer_final_wasm);
            seed_extracted_metadata(
                &ctx,
                "app:consumer",
                &consumer_final_wasm,
                &agent_types("FooAgent"),
            );
            format!("touch {consumer_extracted_component_metadata}")
        };
        for component_name in ["app:producer", "app:consumer"] {
            seed_extraction_marker(&ctx, component_name);
        }

        let guest_output_dir = case.guest_output_dir;
        let external = case
            .external
            .map(|(agents, output_dir)| {
                let output_dir = output_dir
                    .map(|output_dir| format!("\n      outputDir: {output_dir}"))
                    .unwrap_or_default();
                format!("\n    external:\n      agents: {agents}{output_dir}")
            })
            .unwrap_or_default();
        fs::write_str(
            ctx.cwd_path_join("golem.yaml"),
            formatdoc! {r#"
                manifestVersion: {MANIFEST_VERSION}

                app: overlapping-bridge-output-dirs

                environments:
                  local:
                    server: local

                components:
                  app:producer:
                    componentWasm: producer-final.wasm

                  app:consumer:
                    templates: rust
                    buildMergeMode: replace
                    componentWasm: consumer-final.wasm
                    build:
                      - command: cp -p {producer_wasm} consumer-final.wasm
                      - command: {write_consumer_metadata}

                bridge:
                  rust:
                    internal:
                      agents: BarAgent
                      outputDir: {guest_output_dir}{external}
            "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
        )
        .unwrap();

        let mut args = vec![cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"];
        if case.repl {
            args.extend(["--repl-bridge-sdk-target", "rust"]);
        }
        let outputs = ctx.cli(args).await;
        assert!(!outputs.success_or_dump(), "{}", case.name);
        assert!(
            outputs.stdout_contains(case.expected_error),
            "{}",
            case.name
        );
        assert!(
            !ctx.cwd_path_join(format!(
                "{guest_output_dir}/bar-agent-guest-client/Cargo.toml"
            ))
            .exists(),
            "{}",
            case.name
        );
    }
}

#[test]
async fn guest_and_external_bridge_same_output_dir_base_generates_sibling_sdks(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: shared-bridge-output-dir-base

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: producer-final.wasm

            bridge:
              rust:
                external:
                  agents: BarAgent
                  outputDir: bridge
                internal:
                  agents: BarAgent
                  outputDir: bridge
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("bridge/bar-agent-client/Cargo.toml")
            .exists()
    );
    assert!(
        ctx.cwd_path_join("bridge/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn component_matcher_guest_and_external_same_output_dir_base_generates_sibling_sdks(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: shared-bridge-output-dir-base-component-matcher

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: producer-final.wasm

            bridge:
              rust:
                external:
                  agents: app:producer
                  outputDir: bridge
                internal:
                  agents: app:producer
                  outputDir: bridge
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("bridge/bar-agent-client/Cargo.toml")
            .exists()
    );
    assert!(
        ctx.cwd_path_join("bridge/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn component_matcher_same_output_dir_base_with_guest_consumer_generates_sibling_sdks(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
    let consumer_component_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");
    copy_placeholder_wasm(producer_wasm, &consumer_component_wasm);
    seed_extracted_metadata(&ctx, "app:consumer", &consumer_component_wasm, "[]");
    seed_extraction_marker(&ctx, "app:consumer");
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: shared-bridge-output-dir-base-component-matcher-with-consumer

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: producer-final.wasm

              app:consumer:
                dir: consumer
                componentWasm: consumer-final.wasm
                build:
                  - command: cp -p {producer_wasm} consumer-final.wasm

            bridge:
              rust:
                external:
                  agents: app:producer
                  outputDir: bridge
                internal:
                  agents: app:producer
                  outputDir: bridge
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("bridge/bar-agent-client/Cargo.toml")
            .exists()
    );
    assert!(
        ctx.cwd_path_join("bridge/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn post_build_guest_bridge_scan_rejects_duplicate_agent(_tracing: &Tracing) {
    for consumer_metadata_is_built in [false, true] {
        let ctx = TestContext::new();
        let producer_wasm = placeholder_component_wasm(&ctx);
        let producer_wasm = producer_wasm.to_str().unwrap();
        let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
        let consumer_final_wasm = ctx.cwd_path_join("consumer/consumer-final.wasm");

        copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

        let extracted_component_metadata_dir =
            ctx.cwd_path_join("golem-temp/extracted-component-metadata");
        fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
        let extracted_agent_types = fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap();
        let bar_agent_types = serde_json::to_string(
            &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
                .unwrap()
                .into_iter()
                .filter(|agent_type| agent_type["type_name"] == "BarAgent")
                .collect::<Vec<_>>(),
        )
        .unwrap();
        seed_extracted_metadata(&ctx, "app:producer", &producer_final_wasm, &bar_agent_types);

        let consumer_final_wasm_hash =
            extracted_component_metadata_path_hash(&ctx, "app:consumer", &consumer_final_wasm);
        let consumer_extracted_component_metadata = format!(
            "golem-temp/extracted-component-metadata/app:consumer-{consumer_final_wasm_hash}.json"
        );
        let write_consumer_metadata = if consumer_metadata_is_built {
            write_extracted_agent_types(
                ctx.cwd_path_join("consumer-agent-types.json"),
                &bar_agent_types,
            )
            .unwrap();
            format!("cp ../consumer-agent-types.json ../{consumer_extracted_component_metadata}")
        } else {
            write_extracted_agent_types(
                ctx.cwd_path_join(&consumer_extracted_component_metadata),
                &bar_agent_types,
            )
            .unwrap();
            format!("touch ../{consumer_extracted_component_metadata}")
        };
        for component_name in ["app:producer", "app:consumer"] {
            seed_extraction_marker(&ctx, component_name);
        }

        fs::create_dir_all(ctx.cwd_path_join("consumer")).unwrap();
        fs::write_str(
            ctx.cwd_path_join("golem.yaml"),
            formatdoc! {r#"
                manifestVersion: {MANIFEST_VERSION}

                app: duplicate-post-build-guest-agent
                environments:
                  local:
                    server: local

                components:
                  app:producer:
                    componentWasm: producer-final.wasm

                  app:consumer:
                    templates: rust
                    dir: consumer
                    dependencies:
                      agents:
                        - app:producer/BarAgent
                    buildMergeMode: replace
                    componentWasm: consumer-final.wasm
                    build:
                      - command: test -f ../golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml
                      - command: cp -p {producer_wasm} consumer-final.wasm
                      - command: {write_consumer_metadata}
            "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
        )
        .unwrap();

        let outputs = ctx
            .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
            .await;
        assert!(!outputs.success_or_dump());
        assert!(
            outputs.stdout_contains(
                "BarAgent is defined by multiple components: app:consumer, app:producer"
            ),
            "consumer metadata is built: {consumer_metadata_is_built}"
        );
        assert!(
            ctx.cwd_path_join(
                "golem-temp/bridge-sdk/rust/internal/bar-agent-guest-client/Cargo.toml"
            )
            .exists()
        );
    }
}

#[test]
async fn agent_name_bridge_matcher_rejects_agent_defined_by_two_components(_tracing: &Tracing) {
    for bridge_mode in ["external", "internal"] {
        let ctx = TestContext::new();
        let placeholder_wasm = placeholder_component_wasm(&ctx);
        let extracted_agent_types = fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap();
        let bar_agent_types = serde_json::to_string(
            &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
                .unwrap()
                .into_iter()
                .filter(|agent_type| agent_type["type_name"] == "BarAgent")
                .collect::<Vec<_>>(),
        )
        .unwrap();
        fs::create_dir_all(ctx.cwd_path_join("golem-temp/extracted-component-metadata")).unwrap();
        for component in ["consumer", "producer"] {
            let component_name = format!("app:{component}");
            let final_wasm = ctx.cwd_path_join(format!("{component}-final.wasm"));
            copy_placeholder_wasm(&placeholder_wasm, &final_wasm);
            seed_extracted_metadata(&ctx, &component_name, &final_wasm, &bar_agent_types);
            seed_extraction_marker(&ctx, &component_name);
        }

        fs::write_str(
            ctx.cwd_path_join("golem.yaml"),
            formatdoc! {r#"
                manifestVersion: {MANIFEST_VERSION}

                app: duplicate-agent-name-matcher

                environments:
                  local:
                    server: local

                components:
                  app:consumer:
                    componentWasm: consumer-final.wasm

                  app:producer:
                    componentWasm: producer-final.wasm

                bridge:
                  rust:
                    {bridge_mode}:
                      agents: BarAgent
                      outputDir: bridge
            "#,
                MANIFEST_VERSION = versions::sdk::MANIFEST,
            },
        )
        .unwrap();

        let outputs = ctx
            .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
            .await;
        assert!(!outputs.success_or_dump(), "bridge mode: {bridge_mode}");
        assert!(
            outputs.stdout_contains(
                "BarAgent is defined by multiple components: app:consumer, app:producer"
            ),
            "bridge mode: {bridge_mode}"
        );
    }
}

#[test]
async fn unselected_external_bridge_output_dir_does_not_block_selected_guest_bridge(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: unselected-external-bridge-output-dir

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: producer-final.wasm

              app:consumer:
                componentWasm: consumer-final.wasm

            bridge:
              rust:
                external:
                  agents: app:consumer
                  outputDir: bridge/bar-agent-guest-client
                internal:
                  agents: BarAgent
                  outputDir: bridge
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:producer",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("bridge/bar-agent-guest-client/Cargo.toml")
            .exists()
    );
}

#[test]
async fn external_bridge_missing_agent_matcher_is_rejected_with_guest_build_plan(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");

    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);

    let extracted_component_metadata_dir =
        ctx.cwd_path_join("golem-temp/extracted-component-metadata");
    fs::create_dir_all(&extracted_component_metadata_dir).unwrap();
    let extracted_agent_types = fs::read_to_string(
        crate::crate_path()
            .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
    )
    .unwrap();
    let producer_agent_types = serde_json::to_string(
        &serde_json::from_str::<Vec<JsonValue>>(&extracted_agent_types)
            .unwrap()
            .into_iter()
            .filter(|agent_type| agent_type["type_name"] == "BarAgent")
            .collect::<Vec<_>>(),
    )
    .unwrap();
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &producer_agent_types,
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: missing-external-bridge-agent-matcher

            environments:
              local:
                server: local

            components:
              app:producer:
                componentWasm: producer-final.wasm

            bridge:
              rust:
                external:
                  agents: MissingAgent
                  outputDir: bridge/external
                internal:
                  agents: BarAgent
                  outputDir: bridge/guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([cmd::BUILD, flag::STEP, "build", flag::STEP, "gen-bridge"])
        .await;
    assert!(!outputs.success_or_dump());
    assert!(outputs.stdout_contains(
        "The following agent matchers were not found during Rust bridge SDK generation: MissingAgent"
    ));
}

#[test]
async fn unselected_guest_component_matcher_does_not_create_selected_build_cycle(
    _tracing: &Tracing,
) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_wasm = producer_wasm.to_str().unwrap();

    fs::create_dir_all(ctx.cwd_path_join("selected")).unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: unselected-guest-component-matcher

            environments:
              local:
                server: local

            components:
              app:selected:
                dir: selected
                componentWasm: selected-final.wasm
                build:
                  - command: echo guest-client is not needed for this selected build
                  - command: cp -p {producer_wasm} selected-final.wasm

              app:unselected:
                componentWasm: unselected-final.wasm

            bridge:
              rust:
                internal:
                  agents: app:unselected
                  outputDir: bridge/guest
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx
        .cli([
            cmd::BUILD,
            "app:selected",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn rust_guest_bridge_unknown_agent_matcher_is_rejected(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let producer_wasm = placeholder_component_wasm(&ctx);
    let producer_final_wasm = ctx.cwd_path_join("producer-final.wasm");
    copy_placeholder_wasm(producer_wasm, &producer_final_wasm);
    seed_extracted_metadata(
        &ctx,
        "app:producer",
        &producer_final_wasm,
        &fs::read_to_string(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    );
    seed_extraction_marker(&ctx, "app:producer");

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: rust-guest-unmatched-agent

            environments:
              local:
                server: local

            components:
              app:producer:
                templates: rust
                buildMergeMode: replace
                componentWasm: producer-final.wasm
                build:
                  - command: "true"

            bridge:
              rust:
                internal:
                  agents: MissingAgent
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx.cli([cmd::BUILD, flag::STEP, "gen-bridge"]).await;
    assert!(!outputs.success_or_dump());
    assert!(outputs.stdout_contains(
        "The following agent matchers were not found during Rust guest bridge SDK generation: MissingAgent"
    ));
}

#[test]
async fn rust_artifact_exports_resolve_cargo_target_in_templates(_tracing: &Tracing) {
    for (manifest, crate_name, export_name, presets) in [
        (
            "builtin-tools/filesystem-tools/golem.yaml",
            "golem_filesystem_tools",
            "filesystem-tools",
            &["release"][..],
        ),
        (
            "builtin-tools/web-fetch/golem.yaml",
            "golem_web_fetch",
            "web-fetch",
            &["release"][..],
        ),
        (
            "plugins/otlp-exporter/components-rust/otlp-exporter/golem.yaml",
            "otlp_exporter",
            "otlp-exporter",
            &["release"][..],
        ),
        (
            "test-components/audit-middleware/golem.yaml",
            "golem_audit_middleware",
            "golem_audit_middleware_release",
            &["release"][..],
        ),
        (
            "test-components/output-redaction/golem.yaml",
            "golem_output_redaction",
            "golem_output_redaction_release",
            &["release"][..],
        ),
        (
            "test-components/agent-counters-v2/golem.yaml",
            "it_agent_counters",
            "it_agent_counters_v2",
            &["debug", "release"][..],
        ),
        (
            "test-components/agent-updates-v1/golem.yaml",
            "it_agent_update",
            "it_agent_update_v1",
            &["debug", "release"][..],
        ),
        (
            "test-components/agent-updates-v2/golem.yaml",
            "it_agent_update",
            "it_agent_update_v2",
            &["debug", "release"][..],
        ),
        (
            "test-components/agent-updates-v3/golem.yaml",
            "it_agent_update",
            "it_agent_update_v3",
            &["debug", "release"][..],
        ),
        (
            "test-components/agent-updates-v4/golem.yaml",
            "it_agent_update",
            "it_agent_update_v4",
            &["debug", "release"][..],
        ),
    ] {
        let mut ctx = TestContext::new();
        let target_dir = ctx.cwd_path_join("redirected cargo target");
        let export_dir = ctx.cwd_path().to_path_buf();
        fs::copy(
            workspace_path().join("test-components/golem-test-components-common.yaml"),
            ctx.cwd_path_join("golem-test-components-common.yaml"),
        )
        .unwrap();
        fs::create_dir_all(ctx.cwd_path_join("app/src")).unwrap();
        ctx.cd("app");
        let mut document = fs::read_to_string(workspace_path().join(manifest)).unwrap();
        if manifest.starts_with("plugins/") {
            document.push_str(indoc! {"

                app: artifact-export
                environments:
                  local:
                    server: local
            "});
        }
        fs::write_str(ctx.cwd_path_join("golem.yaml"), document).unwrap();
        fs::write_str(
            ctx.cwd_path_join("Cargo.toml"),
            formatdoc! {r#"
                [package]
                name = "{crate_name}"
                version = "0.0.0"
                edition = "2024"
                [lib]
                crate-type = ["cdylib"]
            "#},
        )
        .unwrap();
        fs::write_str(ctx.cwd_path_join("src/lib.rs"), "").unwrap();
        ctx.add_env_var("CARGO_TARGET_DIR", target_dir.to_string_lossy());
        for preset in ["debug", "release"] {
            let source = target_dir.join(format!("wasm32-wasip2/{preset}/{crate_name}.wasm"));
            fs::create_dir_all(source.parent().unwrap()).unwrap();
            fs::write(
                &source,
                wat::parse_str(format!("(component ${preset})")).unwrap(),
            )
            .unwrap();
        }
        for preset in presets {
            let result = ctx.cli(["exec", "-P", preset, "copy"]).await;
            assert!(result.success_or_dump(), "{manifest}: {preset}");
            let export = if presets.len() == 1 {
                format!("{export_name}.wasm")
            } else {
                format!("{export_name}_{preset}.wasm")
            };
            assert_eq!(
                fs::read(export_dir.join(export)).unwrap(),
                wat::parse_str(format!("(component ${preset})")).unwrap(),
                "{manifest}: {preset}"
            );
        }
    }
}

#[test]
async fn build_preserves_wasm_bytes(_tracing: &Tracing) {
    let ctx = TestContext::new();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}
            app: unchanged-wasm
            environments:
              local:
                server: local
            components:
              app:example:
                componentWasm: component.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();
    let source = ctx.cwd_path_join("component.wasm");
    for component in [
        r#"(component $toolchain-name (@custom "version" "2.3.4"))"#,
        r#"(component $new-name (@custom "version" "3.4.5"))"#,
    ] {
        let original = wat::parse_str(component).unwrap();
        fs::write(&source, &original).unwrap();
        super::backdate_mtime(&source);
        let modified = std::fs::metadata(&source).unwrap().modified().unwrap();
        for force in [false, false, true] {
            let mut args = vec![cmd::BUILD, flag::STEP, "build"];
            if force {
                args.push(flag::FORCE_BUILD);
            }
            let result = ctx.cli(args).await;
            assert!(result.success_or_dump());
            assert_eq!(fs::read(&source).unwrap(), original);
            assert_eq!(
                std::fs::metadata(&source).unwrap().modified().unwrap(),
                modified
            );
            assert!(!ctx.cwd_path_join("golem-temp/final-wasm").exists());
        }
    }
    std::fs::remove_file(&source).unwrap();
    let result = ctx.cli([cmd::BUILD, flag::STEP, "build"]).await;
    assert!(!result.success());
}

#[test]
async fn build_selects_preset_wasm_metadata_optimized_quick_optimized(_tracing: &Tracing) {
    let ctx = TestContext::new();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}
            app: preset-wasm-selection
            environments:
              local:
                server: local
                componentPresets: optimized
            components:
              app:example:
                templates: ts
                presets:
                  optimized:
                    buildMergeMode: replace
                    build: []
                  quick:
                    buildMergeMode: replace
                    build: []
            bridge:
              rust:
                external:
                  agents: "*"
                  outputDir: bridge
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();
    let agent_types: Vec<JsonValue> =
        serde_json::from_str(
            &fs::read_to_string(ctx.test_data_path_join(
                "goldenfiles/extracted-agent-types/code_first_snippets_ts.json",
            ))
            .unwrap(),
        )
        .unwrap();
    let mut artifacts = Vec::new();
    for (preset, suffix, agent_name) in [
        ("optimized", "preinitialized", "BarAgent"),
        ("quick", "dynamic", "FooAgent"),
    ] {
        let path = ctx.cwd_path_join(format!("golem-temp/agents/app_example.{suffix}.wasm"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let bytes = wat::parse_str(format!(
            r#"(component ${preset} (@custom "version" "{preset}"))"#
        ))
        .unwrap();
        fs::write(&path, &bytes).unwrap();
        super::backdate_mtime(&path);
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let metadata = agent_types
            .iter()
            .filter(|agent| agent["type_name"] == agent_name)
            .collect::<Vec<_>>();
        assert_eq!(metadata.len(), 1);
        seed_extracted_metadata(
            &ctx,
            "app:example",
            &path,
            &serde_json::to_string(&metadata).unwrap(),
        );
        artifacts.push((path, bytes, modified));
    }
    seed_extraction_marker(&ctx, "app:example");

    for (preset, selected, unselected) in [
        ("optimized", "bar-agent-client", "foo-agent-client"),
        ("quick", "foo-agent-client", "bar-agent-client"),
        ("optimized", "bar-agent-client", "foo-agent-client"),
    ] {
        let result = ctx
            .cli([
                cmd::BUILD,
                "-P",
                preset,
                flag::STEP,
                "build",
                flag::STEP,
                "gen-bridge",
            ])
            .await;
        assert!(result.success_or_dump());
        assert!(
            ctx.cwd_path_join(format!("bridge/{selected}/Cargo.toml"))
                .exists()
        );
        assert!(
            !ctx.cwd_path_join(format!("bridge/{unselected}/Cargo.toml"))
                .exists()
        );
        for (path, bytes, modified) in &artifacts {
            assert_eq!(&fs::read(path).unwrap(), bytes);
            assert_eq!(
                &std::fs::metadata(path).unwrap().modified().unwrap(),
                modified
            );
        }
        std::fs::remove_dir_all(ctx.cwd_path_join("bridge")).unwrap();
    }
}

#[test]
#[timeout("20 minutes")]
async fn optimized_builds_snapshot_module_level_http(_tracing: &Tracing) {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Requests 1 and 2 receive distinct markers. Later connections close without a response,
    // so module initialization fails.
    let peer = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = peer.local_addr().unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let connections = Arc::new(AtomicUsize::new(0));
    let (served, accepted) = (requests.clone(), connections.clone());
    let server = tokio::spawn(async move {
        loop {
            let (mut socket, _) = peer.accept().await.unwrap();
            accepted.fetch_add(1, Ordering::SeqCst);
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                match socket.read_u8().await {
                    Ok(byte) => request.push(byte),
                    Err(_) => break,
                }
            }
            if !request.starts_with(b"GET /marker HTTP/1.1\r\n") {
                continue;
            }
            let count = served.fetch_add(1, Ordering::SeqCst) + 1;
            if count <= 2 {
                let body = format!("remote-marker-{count}");
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        }
    });

    let mut ctx = TestContext::new();
    ctx.start_server().await;
    let output = ctx
        .cli([flag::YES, cmd::NEW, "http-snapshot", flag::TEMPLATE, "ts"])
        .await;
    assert!(output.success_or_dump());
    ctx.cd("http-snapshot");
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {version}
            app: http-snapshot
            tools:
              bash:
                release: {{ account: builtin-tool-owner@golem.cloud, name: bash, version: "{bash_version}" }}
                filesystemAccess: allowed
            environments:
              local:
                server: local
                componentPresets: optimized
            components:
              http-snapshot:agent:
                templates: ts
        "#,
            version = versions::sdk::MANIFEST,
            bash_version = golem_common::model::tool::BUILTIN_BASH_TOOL_VERSION
        },
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("src/counter-agent.ts"),
        formatdoc! {r#"
            import {{ z }} from 'zod';
            import {{ defineAgent, method }} from '@golemcloud/golem-ts-sdk';

            const marker = await (await fetch('http://{address}/marker')).text();

            const SnapshotAgent = defineAgent({{
              name: 'SnapshotAgent',
              id: {{ name: z.string() }},
              methods: {{ marker: method({{ input: {{}}, returns: z.string() }}) }},
            }});

            SnapshotAgent.implement({{
              init: () => ({{}}),
              methods: {{ async marker() {{ return marker; }} }},
            }});
        "#},
    )
    .unwrap();
    let wasm = ctx.cwd_path_join("golem-temp/agents/http_snapshot_agent.preinitialized.wasm");
    let modified = |path: &Path| std::fs::metadata(path).unwrap().modified().unwrap();
    let contains = |marker: &str| {
        let bytes = std::fs::read(&wasm).unwrap();
        bytes
            .windows(marker.len())
            .any(|window| window == marker.as_bytes())
    };

    // The build initializes the module once and keeps the response in the snapshot.
    let output = ctx.cli([flag::YES, cmd::BUILD]).await;
    assert!(output.success_or_dump());
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert!(contains("remote-marker-1"));

    // Unchanged inputs keep the snapshot up to date and send no request.
    let snapshot = modified(&wasm);
    let output = ctx.cli([flag::YES, cmd::BUILD]).await;
    assert!(output.success_or_dump());
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert_eq!(modified(&wasm), snapshot);

    // A forced build initializes again, snapshots the new response and reuses native code.
    let output = ctx.cli([flag::YES, cmd::BUILD, flag::FORCE_BUILD]).await;
    assert!(output.success_or_dump());
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    assert!(contains("remote-marker-2"));
    assert!(!contains("remote-marker-1"));
    let hits = output
        .stdout()
        .find_map(|line| {
            line.trim_start()
                .strip_prefix("Compilation cache ")?
                .split_once(" hits")?
                .0
                .parse::<u64>()
                .ok()
        })
        .expect("missing compilation cache statistics");
    assert!(hits > 0);

    // Discovery and the worker use the snapshot without requests.
    let output = ctx.cli([flag::YES, cmd::DEPLOY]).await;
    assert!(output.success_or_dump());
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    let invoke = [
        flag::YES,
        cmd::AGENT,
        cmd::INVOKE,
        "SnapshotAgent(\"a\")",
        "marker",
    ];
    let output = ctx.cli(invoke).await;
    assert!(output.success_or_dump());
    assert!(output.stdout_contains("remote-marker-2"));
    assert_eq!(requests.load(Ordering::SeqCst), 2);

    // A failed request fails the build and does not change the deployed agent.
    let output = ctx.cli([flag::YES, cmd::BUILD, flag::FORCE_BUILD]).await;
    assert!(!output.success());
    assert!(output.stdout_contains("Failed to pre-initialize component http-snapshot:agent"));
    assert_eq!(requests.load(Ordering::SeqCst), 3);
    let output = ctx.cli(invoke).await;
    assert!(output.success_or_dump());
    assert!(output.stdout_contains("remote-marker-2"));

    // Without Wizer, synchronous discovery cannot wait for host work and never sends the request.
    let output = ctx.cli([flag::YES, cmd::DEPLOY, "-P", "quick"]).await;
    assert!(!output.success());
    assert!(output.stdout_contains("http_snapshot_agent.dynamic.wasm"));
    assert!(output.stderr_contains("Module initialization is pending in a synchronous export"));
    assert_eq!(requests.load(Ordering::SeqCst), 3);
    assert_eq!(connections.load(Ordering::SeqCst), 3);
    let output = ctx.cli(invoke).await;
    assert!(output.success_or_dump());
    assert!(output.stdout_contains("remote-marker-2"));
    server.abort();
}

#[test]
async fn app_build_with_rust_component(_tracing: &Tracing) {
    let app_name = "test-app-name";

    let mut ctx = TestContext::new();
    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "rust"])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);
    ctx.add_env_var(
        "CARGO_TARGET_DIR",
        ctx.cwd_path_join("target").to_string_lossy().into_owned(),
    );

    // First build
    let outputs = ctx.cli([cmd::BUILD]).await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains("Compiling test_app_name_rust_main v0.0.1"));

    assert!(
        ctx.cwd_path_join("target/wasm32-wasip2/debug/test_app_name_rust_main.wasm")
            .is_file()
    );
    let wasm_path = ctx.cwd_path_join("target/wasm32-wasip2/debug/test_app_name_rust_main.wasm");
    let wasm = fs::read(&wasm_path).unwrap();
    let wasm_modified = std::fs::metadata(&wasm_path).unwrap().modified().unwrap();

    // Rebuild - 1
    let outputs = ctx.cli([cmd::BUILD]).await;
    assert!(outputs.success_or_dump());
    assert!(!outputs.stdout_contains("Compiling test_app_name_rust_main v0.0.1"));
    assert_eq!(fs::read(&wasm_path).unwrap(), wasm);
    assert_eq!(
        std::fs::metadata(&wasm_path).unwrap().modified().unwrap(),
        wasm_modified
    );

    // Rebuild - 2
    let outputs = ctx.cli([cmd::BUILD]).await;
    assert!(outputs.success_or_dump());
    assert!(!outputs.stdout_contains("Compiling test_app_name_rust_main v0.0.1"));

    // Rebuild - 3 - force, but cargo is smart to skip actual compile
    let outputs = ctx.cli([cmd::BUILD, flag::FORCE_BUILD]).await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains("Finished `dev` profile"));

    // Rebuild - 4
    let outputs = ctx.cli([cmd::BUILD]).await;
    assert!(outputs.success_or_dump());
    assert!(!outputs.stdout_contains("Compiling test_app_name_rust_main v0.0.1"));

    // Clean
    let outputs = ctx.cli([cmd::BUILD]).await;
    assert!(outputs.success_or_dump());

    // Rebuild - 5
    let outputs = ctx.cli([cmd::BUILD]).await;
    assert!(outputs.success_or_dump());
    assert!(!outputs.stdout_contains("Compiling test_app_name_rust_main v0.0.1"));
}

#[test]
async fn build_check(_tracing: &Tracing) {
    let app_name = "test-app-check-step";

    let mut ctx = TestContext::new();
    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            app_name,
            flag::TEMPLATE,
            "ts",
            flag::TEMPLATE,
            "rust",
        ])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);

    // Phase 1: baseline check on a freshly generated mixed TS+Rust app.
    let outputs = ctx.cli([cmd::BUILD, flag::STEP, "check"]).await;
    assert!(outputs.success_or_dump());

    let ts_component_dir = Path::new("ts-main");
    let rust_component_dir = Path::new("rust-main");

    let package_json_path = ctx.cwd_path_join("package.json");
    let mut package_json: JsonValue =
        serde_json::from_str(fs::read_to_string(&package_json_path).unwrap().as_str()).unwrap();

    package_json["dependencies"]["@golemcloud/golem-ts-sdk"] =
        JsonValue::String("0.0.1".to_string());
    fs::write_str(
        &package_json_path,
        serde_json::to_string_pretty(&package_json).unwrap(),
    )
    .unwrap();

    let tsconfig_path = ctx.cwd_path_join(ts_component_dir.join("tsconfig.json"));
    let mut tsconfig: JsonValue =
        serde_json::from_str(fs::read_to_string(&tsconfig_path).unwrap().as_str()).unwrap();

    tsconfig["compilerOptions"]["moduleResolution"] = JsonValue::String("node".to_string());
    fs::write_str(
        &tsconfig_path,
        serde_json::to_string_pretty(&tsconfig).unwrap(),
    )
    .unwrap();

    let cargo_toml_path = ctx.cwd_path_join(rust_component_dir.join("Cargo.toml"));
    let mut cargo_toml: DocumentMut = fs::read_to_string(&cargo_toml_path)
        .unwrap()
        .parse()
        .unwrap();
    cargo_toml["dependencies"]["golem-rust"] = value("999.0.0");
    fs::write_str(&cargo_toml_path, cargo_toml.to_string()).unwrap();

    // Check reports repairs without applying them, including with --yes.
    let paths = [&package_json_path, &tsconfig_path, &cargo_toml_path];
    let before = paths.map(|path| fs::read_to_string(path).unwrap());
    let outputs = ctx.cli([flag::YES, cmd::BUILD, flag::STEP, "check"]).await;
    assert!(outputs.success_or_dump());
    assert!(
        outputs.stdout_contains("Planned required changes for dependencies and configurations")
    );
    assert!(!outputs.stdout_contains("Applying dependency and configuration updates"));
    assert_eq!(paths.map(|path| fs::read_to_string(path).unwrap()), before);

    fs::write_str(
        &package_json_path,
        serde_json::to_string_pretty(&serde_json::json!({
            "name": "app",
            // The TypeScript agents import `zod`; the build check treats zod as an
            // optional dependency (only validated when present), so keep it here —
            // wiping it would leave the restored app unable to resolve the import.
            "dependencies": { "zod": versions::ts_dep::ZOD },
            "devDependencies": {}
        }))
        .unwrap(),
    )
    .unwrap();

    let mut cargo_toml: DocumentMut = fs::read_to_string(&cargo_toml_path)
        .unwrap()
        .parse()
        .unwrap();
    cargo_toml["dependencies"] = toml_edit::Item::Table(toml_edit::Table::default());
    // The check does not infer a component's export role, so retain the SDK defaults and agent feature.
    cargo_toml["dependencies"]["golem-rust"] = sdk_overrides()
        .unwrap()
        .golem_rust_dependency()
        .as_toml_item(&["default", "export_golem_agentic"])
        .unwrap();
    fs::write_str(&cargo_toml_path, cargo_toml.to_string()).unwrap();

    // Missing dependencies also remain unchanged during check.
    let before = paths.map(|path| fs::read_to_string(path).unwrap());
    let outputs = ctx.cli([flag::YES, cmd::BUILD, flag::STEP, "check"]).await;
    assert!(outputs.success_or_dump());
    assert!(
        outputs.stdout_contains("Planned required changes for dependencies and configurations")
    );
    assert!(!outputs.stdout_contains("Applying dependency and configuration updates"));
    assert_eq!(paths.map(|path| fs::read_to_string(path).unwrap()), before);

    // An authorized build applies repairs and reloads them before executing.
    let outputs = ctx.cli([flag::YES, cmd::BUILD]).await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn build_check_does_not_require_typed_dependency_provider_metadata(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let component_wasm = placeholder_component_wasm(&ctx);
    let component_wasm = component_wasm.to_str().unwrap();

    fs::create_dir_all(ctx.cwd_path_join("provider/src")).unwrap();
    fs::create_dir_all(ctx.cwd_path_join("consumer/src")).unwrap();
    for component_dir in ["provider", "consumer"] {
        fs::write_str(
            ctx.cwd_path_join(format!("{component_dir}/Cargo.toml")),
            formatdoc! {r#"
                [package]
                name = "{component_dir}"
                version = "0.1.0"
                edition = "2021"

                [lib]
                crate-type = ["cdylib"]
                path = "src/lib.rs"
            "#},
        )
        .unwrap();
        fs::write_str(ctx.cwd_path_join(format!("{component_dir}/src/lib.rs")), "").unwrap();
    }

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: check-typed-dependency-provider

            environments:
              local:
                server: local

            components:
              app:provider:
                templates: rust
                dir: provider
                buildMergeMode: replace
                componentWasm: provider-final.wasm
                build:
                  - command: cp -p {component_wasm} provider-final.wasm

              app:consumer:
                templates: rust
                dir: consumer
                dependencies:
                  agents:
                    - app:provider/BarAgent
                buildMergeMode: replace
                componentWasm: consumer-final.wasm
                build:
                  - command: cp -p {component_wasm} consumer-final.wasm
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    let outputs = ctx.cli([flag::YES, cmd::BUILD, flag::STEP, "check"]).await;
    assert!(outputs.success_or_dump());
}

#[test]
async fn app_new_language_hints(_tracing: &Tracing) {
    let ctx = TestContext::new();
    let outputs = ctx.cli([flag::YES, cmd::NEW, "dummy-app-name"]).await;
    assert!(!outputs.success());
    // Missing template is a usage error, so the help (with the languages) goes to stderr
    assert!(outputs.stderr_contains("Available languages:"));

    let languages_without_templates = GuestLanguage::iter()
        .filter(|language| !outputs.stderr_contains(format!("- {language}")))
        .collect::<Vec<_>>();

    assert!(
        languages_without_templates.is_empty(),
        "{:?}",
        languages_without_templates
    );
}

#[test]
async fn app_new_unpacks_embedded_bootstrap_skills(_tracing: &Tracing) {
    for (app_name, language) in [
        ("test-app-embedded-skills-ts", "ts"),
        ("test-app-embedded-skills-effect", "effect"),
        ("test-app-embedded-skills-rust", "rust"),
        ("test-app-embedded-skills-scala", "scala"),
    ] {
        let mut ctx = TestContext::new();
        let outputs = ctx
            .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, language])
            .await;
        assert!(outputs.success_or_dump(), "language={language}");

        ctx.cd(app_name);

        assert!(
            ctx.cwd_path_join(".agents/skills/golem-new-project/SKILL.md")
                .exists(),
            "missing embedded bootstrap skill for {language}",
        );

        if language == "ts" {
            assert!(
                ctx.cwd_path_join(".agents/skills/golem-add-npm-package/SKILL.md")
                    .exists(),
                "missing TypeScript npm-package skill",
            );
            assert!(
                !ctx.cwd_path_join(".agents/skills/golem-add-npm-package-effect/SKILL.md",)
                    .exists(),
                "Effect npm-package skill leaked into TypeScript template",
            );
        } else if language == "effect" {
            assert!(
                ctx.cwd_path_join(".agents/skills/golem-add-npm-package-effect/SKILL.md",)
                    .exists(),
                "missing Effect npm-package skill",
            );
            assert!(
                !ctx.cwd_path_join(".agents/skills/golem-add-npm-package/SKILL.md")
                    .exists(),
                "TypeScript npm-package skill leaked into Effect template",
            );
        }

        let claude_link = ctx.cwd_path_join(".claude");
        assert!(
            claude_link.is_symlink(),
            "missing .claude symlink for {language}",
        );
    }
}

#[test]
async fn completion(_tracing: &Tracing) {
    let ctx = TestContext::new();

    let outputs = ctx.cli([cmd::COMPLETION, "bash"]).await;
    assert!(outputs.success(), "bash");

    let outputs = ctx.cli([cmd::COMPLETION, "elvish"]).await;
    assert!(outputs.success(), "elvish");

    let outputs = ctx.cli([cmd::COMPLETION, "fish"]).await;
    assert!(outputs.success(), "fish");

    let outputs = ctx.cli([cmd::COMPLETION, "powershell"]).await;
    assert!(outputs.success(), "powershell");

    let outputs = ctx.cli([cmd::COMPLETION, "zsh"]).await;
    assert!(outputs.success(), "zsh");
}

#[test]
async fn ts_repl_interactive(_tracing: &Tracing) {
    let mut ctx = TestContext::new();
    let app_name = "test-app-repl-interactive";

    ctx.start_server().await;

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "ts"])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);

    fs::write_str(
        ctx.cwd_path_join(Path::new("src").join("sample-agent.ts")),
        indoc! {
            r#"
            import { z } from 'zod';
            import { defineAgent, method } from '@golemcloud/golem-ts-sdk';

            export const SampleAgent = defineAgent({
                name: 'SampleAgent',
                id: {
                    name: z.string(),
                    region: z.string(),
                    mode: z.enum(['fast', 'safe']),
                    complex: z.object({ a: z.number(), b: z.string() }).optional(),
                },
                methods: {
                    sampleMethod: method({
                        input: {},
                        returns: z.number(),
                        promptHint: 'Run sample method',
                        description: 'Runs the sample method and returns the new value',
                    }),
                },
            });

            export const SampleAgentImpl = SampleAgent.implement({
                init: ({ id }) => ({
                    name: id.name,
                    region: id.region,
                    mode: id.mode,
                    complex: id.complex ?? { a: 0, b: 'default' },
                    value: 0,
                }),
                methods: {
                    sampleMethod() {
                        this.value += 1;
                        return this.value;
                    },
                },
            });
            "#
        },
    )
    .unwrap();

    fs::write_str(
        ctx.cwd_path_join(Path::new("src").join("main.ts")),
        indoc! {
            r#"
            import './counter-agent.js';
            import './sample-agent.js';
            "#
        },
    )
    .unwrap();

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    ctx.cli_interactive_repl_test(
        [
            cmd::REPL,
            flag::LANGUAGE,
            "ts",
            flag::YES,
            "--disable-stream",
        ],
        move |session| {
            let agent_type_info_regex = indoc! {
                r#"(?sx)
            Available\s+agent\s+client\s+types:
            .*
            (
                SampleAgent\.upsert\(
                    name:\s*string,\s*
                    region:\s*string,\s*
                    mode:\s*"fast"\s*\|\s*"safe",\s*
                    complex\?:\s*.*
                \)
                .*
                CounterAgent\.upsert\(name:\s*string\)
            |
                CounterAgent\.upsert\(name:\s*string\)
                .*
                SampleAgent\.upsert\(
                    name:\s*string,\s*
                    region:\s*string,\s*
                    mode:\s*"fast"\s*\|\s*"safe",\s*
                    complex\?:\s*.*
                \)
            )
            .*"#
            };

            let methods_regex = indoc! {
                r#"(?sx)
            (
                sampleMethod:\s*\(\)\s*=>\s*number
                .*
                increment:\s*\(\)\s*=>\s*number
            |
                increment:\s*\(\)\s*=>\s*number
                .*
                sampleMethod:\s*\(\)\s*=>\s*number
            )"#
            };

            session.set_expect_timeout(Some(Duration::from_secs(300)));
            session.expect_str("golem-ts-repl[test-app-repl-interactive][local]>")?;
            session.send_line_and_expect_regex(".agent-type-info", agent_type_info_regex)?;
            session.expect_regex(methods_regex)?;

            session.set_expect_timeout(Some(Duration::from_secs(10)));

            // Hints on "enter"
            {
                session.send_line_wait_eval_expect_str("Counter", "CounterAgent")?;
                session.send_line_wait_eval_expect_regex("CounterAgent.", "create .*getById .*upsert")?;
                session.send_line_wait_eval_expect_regex(
                    "CounterAgent.upsert",
                    "\\(method\\) CounterAgent\\.upsert\\(name: string\\): CounterAgent",
                )?;
                session.send_line_wait_eval_expect_str("CounterAgent.upsert(", "\"?\"")?;
                session.send_line_wait_eval_expect_regex(
                    "CounterAgent.create(\"xyz\")",
                    "awaiting Promise<.*CounterAgent>",
                )?;

                session.send_line_wait_eval_expect_str(
                    "(await CounterAgent.create(\"xyz\")).",
                    "increment",
                )?;

                session.send_line_wait_eval_expect_str(
                    "CounterAgent.create(\"xyz\").then(c => c.",
                    "increment",
                )?;

                session.send_line_wait_eval_expect_str("Sample", "SampleAgent")?;

                session.send_line_wait_eval_expect_regex(
                    "(await SampleAgent.create(\"xyz\", \"eu\", \"fast\", { a: 1, b: \"x\" })).",
                    "sampleMethod",
                )?;

                session.send_line_wait_eval_expect_regex(
                    "SampleAgent.create(\"xyz\", \"eu\", \"fast\", { a: 1, b: \"x\" }).then(c => c.",
                    "sampleMethod",
                )?;
            }

            // Hints on "tab"
            {
                session.send_tab_wait_completion_expect_str("Counter", "Agent")?;
                session.kill_line()?;

                session.send_tab_list_wait_completion_expect_regex(
                    "CounterAgent.",
                    "create .*getById .*upsert",
                )?;
                session.kill_line()?;

                session.send_tab_wait_completion_expect_str("CounterAgent.g", "et")?;
                session.kill_line()?;

                session.send_tab_list_wait_completion_expect_regex(
                    "CounterAgent.get",
                    "getById .*getConfiguration",
                )?;
                session.kill_line()?;

                session.send_tab_wait_completion_expect_str("CounterAgent.upsert(", "\"?\"")?;
                session.kill_line()?;

                session.send_tab_list_wait_completion_expect_regex(
                    "(await CounterAgent.create(\"xyz\")).",
                    "increment",
                )?;
                session.kill_line()?;

                session.send_tab_list_wait_completion_expect_regex(
                    "CounterAgent.create(\"xyz\").then(x => x.",
                    "increment",
                )?;
                session.kill_line()?;

                session.send_tab_wait_completion_expect_str("Sample", "Agent")?;
                session.kill_line()?;

                session.send_tab_list_wait_completion_expect_regex(
                    "(await SampleAgent.create(\"xyz\", \"eu\", \"fast\", { a: 1, b: \"x\" })).",
                    "sampleMethod",
                )?;
                session.kill_line()?;

                session.send_tab_list_wait_completion_expect_regex(
                    "SampleAgent.create(\"xyz\", \"eu\", \"fast\", { a: 1, b: \"x\" }).then(x => x.",
                    "sampleMethod",
                )?;
                session.kill_line()?;
            }

            Ok(())
        },
    )
    .await;
}

#[test]
#[timeout("5 minutes")]
async fn ts_repl_foreground_cli_terminal_control(_tracing: &Tracing) {
    let mut ctx = TestContext::new();
    let app_name = "test-ts-repl-foreground-cli";

    ctx.start_server().await;

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "ts"])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    ctx.cli_interactive_repl_test(
        [cmd::REPL, flag::LANGUAGE, "ts", "--disable-stream"],
        move |session| {
            session.set_expect_timeout(Some(Duration::from_secs(300)));
            session.expect_regex(r"golem-ts-repl\[[^\]]+\]\[[^\]]+\]>")?;

            session.set_expect_timeout(Some(Duration::from_secs(120)));
            session.send_line_and_expect_str(
                r#"await CounterAgent.create("x").then(_ => "AGENT_CREATED_1")"#,
                "AGENT_CREATED_1",
            )?;
            session.expect_regex(r"golem-ts-repl\[[^\]]+\]\[[^\]]+\]>")?;

            session.send_line_and_expect_regex(
                ".deploy --reset",
                r"Deleting [0-9]+ agents\(s\), do you want to continue",
            )?;
            session.send_line("y")?;
            session.expect_str("Reloading TypeScript REPL")?;
            session.expect_regex(r"golem-ts-repl\[[^\]]+\]\[[^\]]+\]>")?;

            session.send_line_and_expect_str(
                r#"await CounterAgent.create("x").then(_ => "AGENT_CREATED_2")"#,
                "AGENT_CREATED_2",
            )?;
            session.expect_regex(r"golem-ts-repl\[[^\]]+\]\[[^\]]+\]>")?;

            session.send_line_and_expect_regex(
                ".deploy --reset",
                r"Deleting [0-9]+ agents\(s\), do you want to continue",
            )?;
            session.send_ctrl_c()?;
            session.expect_str("Operation was interrupted by the user")?;
            session.expect_regex(r"golem-ts-repl\[[^\]]+\]\[[^\]]+\]>")?;

            session
                .send_line_and_expect_regex(".agent-list --refresh", r"CounterA|Agent|Component")?;
            std::thread::sleep(Duration::from_secs(2));
            session.send_ctrl_c()?;
            session.expect_regex(r"golem-ts-repl\[[^\]]+\]\[[^\]]+\]>")?;

            session.send_line(".exit")?;
            session.expect_eof()?;

            Ok(())
        },
    )
    .await;
}

#[test]
async fn manifest_plugins_install_on_deploy_and_uninstall_when_removed(_tracing: &Tracing) {
    let mut ctx = TestContext::new();
    let app_name = "plugin-app";

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "rust"])
        .await;
    assert!(outputs.success_or_dump());
    ctx.cd(app_name);
    ctx.start_server().await;

    let outputs = ctx
        .cli([flag::FORMAT, "json", cmd::PLUGIN, cmd::LIST])
        .await;
    assert!(outputs.success_or_dump());
    let version = outputs
        .stdout_json::<serde_json::Value>()
        .iter()
        .filter_map(|list| list["plugins"].as_array())
        .flatten()
        .find(|entry| entry["plugin"]["name"] == "golem-otlp-exporter")
        .and_then(|entry| entry["plugin"]["version"].as_str().map(str::to_string))
        .expect("the server lists the built-in OTLP exporter plugin");

    let write_manifest = |plugins: &str| {
        fs::write_str(
            ctx.cwd_path_join("golem.yaml"),
            formatdoc! {"
                manifestVersion: {MANIFEST_VERSION}
                app: {app_name}
                tools:
                  bash:
                    release: {{ account: builtin-tool-owner@golem.cloud, name: bash, version: \"{bash_version}\" }}
                    filesystemAccess: allowed
                environments:
                  local:
                    server: local
                    componentPresets: debug
                components:
                  {app_name}:rust-main:
                    templates: rust
                agents:
                  CounterAgent:
                    plugins: {plugins}
            ",
                MANIFEST_VERSION = versions::sdk::MANIFEST,
                bash_version = golem_common::model::tool::BUILTIN_BASH_TOOL_VERSION
            },
        )
        .unwrap();
    };
    let installed_plugins = || async {
        let outputs = ctx
            .cli([
                cmd::COMPONENT,
                cmd::GET,
                &format!("{app_name}:rust-main"),
                flag::FORMAT,
                "json",
            ])
            .await;
        assert!(outputs.success_or_dump());
        outputs.stdout_json::<serde_json::Value>()[0]["agentTypeProvisionConfigs"]["CounterAgent"]
            ["plugins"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    };

    write_manifest(&format!(
        r#"[{{ installationName: export-telemetry, name: golem-otlp-exporter, version: "{version}", parameters: {{ endpoint: "http://127.0.0.1:4318" }} }}]"#
    ));
    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());
    let plugins = installed_plugins().await;
    assert_eq!(plugins.len(), 1, "{plugins:?}");
    assert_eq!(plugins[0]["pluginName"], "golem-otlp-exporter");
    assert_eq!(plugins[0]["installationName"], "export-telemetry");
    assert_eq!(plugins[0]["pluginVersion"], version.as_str());
    // Each installation parameter is a JSON-encoded value of the declared config type.
    let endpoint = plugins[0]["parameters"]["endpoint"]
        .as_str()
        .expect("installation parameters are strings");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(endpoint).unwrap(),
        "http://127.0.0.1:4318"
    );

    write_manifest("[]");
    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());
    assert_eq!(installed_plugins().await, Vec::<serde_json::Value>::new());
}

#[test]
async fn basic_ifs_deploy(_tracing: &Tracing) {
    let mut ctx = TestContext::new();
    let app_name = "test-app-name";

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "rust"])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {"
            manifestVersion: {MANIFEST_VERSION}

            app: test-app-name

            tools:
              bash:
                release: {{ account: builtin-tool-owner@golem.cloud, name: bash, version: '{bash_version}' }}
                filesystemAccess: allowed

            environments:
              local:
                server: local
                componentPresets: debug
              cloud:
                server: cloud
                componentPresets: release

            components:
              test-app-name:rust-main:
                templates: rust
                presets:
                  debug:
                    files:
                    - sourcePath: Cargo.toml
                      targetPath: /Cargo.toml
                      permissions: read-only
                    - sourcePath: src/lib.rs
                      targetPath: /src/lib.rs
                      permissions: read-write

        ", MANIFEST_VERSION = versions::sdk::MANIFEST, bash_version = golem_common::model::tool::BUILTIN_BASH_TOOL_VERSION},
    )
    .unwrap();

    ctx.start_server().await;

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains_ordered([
        "+components:",
        "+  test-app-name:rust-main:",
        "+    agents:",
        "+      CounterAgent:",
        "+        files:",
        "+          /Cargo.toml:",
        "+            permissions: readonly",
        "+            hash:",
        "+          /src/lib.rs:",
        "+            permissions: read-write",
        "+            hash:",
        "Planning",
        "- create component test-app-name:rust-main",
    ]));

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {"
            manifestVersion: {MANIFEST_VERSION}

            app: test-app-name

            tools:
              bash:
                release: {{ account: builtin-tool-owner@golem.cloud, name: bash, version: '{bash_version}' }}
                filesystemAccess: allowed

            environments:
              local:
                server: local
                componentPresets: debug
              cloud:
                server: cloud
                componentPresets: release

            components:
              test-app-name:rust-main:
                templates: rust
                presets:
                  debug:
                    files:
                    - sourcePath: Cargo.toml
                      targetPath: /Cargo2.toml
                      permissions: read-only
                    - sourcePath: src/lib.rs
                      targetPath: /src/lib.rs
                      permissions: read-only

        ", MANIFEST_VERSION = versions::sdk::MANIFEST, bash_version = golem_common::model::tool::BUILTIN_BASH_TOOL_VERSION},
    )
    .unwrap();

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains_ordered([
        "  Planning ",
        "      Component changes:",
        "        - update component test-app-name:rust-main, changes:",
        "          - provision configs",
        "            - update agent type CounterAgent:",
        "              - files",
        "                - remove /Cargo.toml",
        "                - add /Cargo2.toml",
        "                - update /src/lib.rs (permissions)",
    ]));

    assert!(outputs.stdout_contains_ordered([
        "  Diffing ",
        "      @@ -8,13 +8,13 @@",
        "               mode: Durable",
        "               snapshotting:",
        "                 type: Disabled",
        "               files:",
        "      -          /Cargo.toml:",
        "      +          /Cargo2.toml:",
        "                   permissions: readonly",
        "                   hash:",
        "                 /src/lib.rs:",
        "      -            permissions: read-write",
        "      +            permissions: readonly",
        "                   hash:",
    ]));

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains("Deployment: no changes required [UP-TO-DATE]"));
}

#[test]
async fn deploy_reset_rejects_invalid_config_and_replaces_incompatible_secrets(_tracing: &Tracing) {
    let mut ctx = TestContext::new();
    let app_name = "test-app-reset-incompatible";

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "ts"])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);
    ctx.start_server().await;

    fs::write_str(
        ctx.cwd_path_join(Path::new("src").join("counter-agent.ts")),
        indoc! {
            r#"
            import { z } from 'zod';
            import { defineAgent, method } from '@golemcloud/golem-ts-sdk';

            export const CounterAgent = defineAgent({
                name: 'CounterAgent',
                id: { name: z.string() },
                config: {
                    value: z.number(),
                },
                methods: {
                    increment: method({
                        input: {},
                        returns: z.number(),
                        promptHint: 'Increase the count by the configured amount',
                        description: 'Increases the count and returns the new value',
                    }),
                },
            });

            export const CounterAgentImpl = CounterAgent.implement({
                init: () => ({ count: 0 }),
                methods: {
                    increment() {
                        this.count += this.config.value;
                        return this.count;
                    },
                },
            });
            "#
        },
    )
    .unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {
            r#"
            manifestVersion: {MANIFEST_VERSION}

            app: test-app-reset-incompatible

            tools:
              bash:
                release: {{ account: builtin-tool-owner@golem.cloud, name: bash, version: "{bash_version}" }}
                filesystemAccess: allowed

            environments:
              local:
                server: local

            components:
              test-app-reset-incompatible:ts-main:
                templates: ts

            agents:
              CounterAgent:
                config:
                  value: 1
            "#,
            MANIFEST_VERSION = versions::sdk::MANIFEST,
            bash_version = golem_common::model::tool::BUILTIN_BASH_TOOL_VERSION
        },
    )
    .unwrap();

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    fs::write_str(
        ctx.cwd_path_join(Path::new("src").join("counter-agent.ts")),
        indoc! {
            r#"
            import { z } from 'zod';
            import { defineAgent, method } from '@golemcloud/golem-ts-sdk';

            export const CounterAgent = defineAgent({
                name: 'CounterAgent',
                id: { name: z.string() },
                config: {
                    value: z.boolean(),
                },
                methods: {
                    increment: method({
                        input: {},
                        returns: z.number(),
                        promptHint: 'Increase the count based on the configured boolean',
                        description: 'Increases the count and returns the new value',
                    }),
                },
            });

            export const CounterAgentImpl = CounterAgent.implement({
                init: () => ({ count: 0 }),
                methods: {
                    increment() {
                        this.count += this.config.value ? 1 : 0;
                        return this.count;
                    },
                },
            });
            "#
        },
    )
    .unwrap();

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(!outputs.success_or_dump());
    assert!(outputs.stdout_contains("Invalid static config for agent CounterAgent:"));
    assert!(outputs.stdout_contains("invalid supplied config value"));

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES, flag::RESET]).await;
    assert!(!outputs.success_or_dump());
    assert!(outputs.stdout_contains("Invalid static config for agent CounterAgent:"));
    assert!(outputs.stdout_contains("invalid supplied config value"));

    let manifest = ctx.cwd_path_join("golem.yaml");
    fs::write_str(
        &manifest,
        fs::read_to_string(&manifest)
            .unwrap()
            .replace("value: 1", "value: true"),
    )
    .unwrap();

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {
            r#"
            manifestVersion: {MANIFEST_VERSION}

            app: test-app-reset-incompatible

            tools:
              bash:
                release: {{ account: builtin-tool-owner@golem.cloud, name: bash, version: "{bash_version}" }}
                filesystemAccess: allowed

            environments:
              local:
                server: local

            components:
              test-app-reset-incompatible:ts-main:
                templates: ts

            agents:
              CounterAgent:
                config:
                  value: true
            secretDefaults:
              local:
                secret: first
                apiKey: stable
            "#,
            MANIFEST_VERSION = versions::sdk::MANIFEST,
            bash_version = golem_common::model::tool::BUILTIN_BASH_TOOL_VERSION
        },
    )
    .unwrap();

    fs::write_str(
        ctx.cwd_path_join(Path::new("src").join("counter-agent.ts")),
        indoc! {
            r#"
            import { z } from 'zod';
            import { defineAgent, method, s } from '@golemcloud/golem-ts-sdk';

            export const CounterAgent = defineAgent({
                name: 'CounterAgent',
                id: { name: z.string() },
                config: {
                    value: z.boolean(),
                    secret: s.secret(z.string()),
                    apiKey: s.secret(z.string()),
                },
                methods: {
                    increment: method({
                        input: {},
                        returns: z.number(),
                        promptHint: 'Increase the count using the configured secret',
                        description: 'Increases the count and returns the new value',
                    }),
                },
            });

            export const CounterAgentImpl = CounterAgent.implement({
                init: () => ({ count: 0 }),
                methods: {
                    async increment() {
                        this.count += this.config.value ? (await this.config.secret.get()).length : 0;
                        return this.count;
                    },
                },
            });
            "#
        },
    )
    .unwrap();

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    // apiKey keeps its compatible type and value, so its default must not be resolved,
    // not even when the incompatible secret gets replaced.
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {
            r#"
            manifestVersion: {MANIFEST_VERSION}

            app: test-app-reset-incompatible

            tools:
              bash:
                release: {{ account: builtin-tool-owner@golem.cloud, name: bash, version: "{bash_version}" }}
                filesystemAccess: allowed

            environments:
              local:
                server: local

            components:
              test-app-reset-incompatible:ts-main:
                templates: ts

            agents:
              CounterAgent:
                config:
                  value: true
            secretDefaults:
              local:
                secret: 42
                apiKey: "{{{{ GOLEM_TEST_RESET_UNSET_API_KEY }}}}"
            "#,
            MANIFEST_VERSION = versions::sdk::MANIFEST,
            bash_version = golem_common::model::tool::BUILTIN_BASH_TOOL_VERSION
        },
    )
    .unwrap();

    fs::write_str(
        ctx.cwd_path_join(Path::new("src").join("counter-agent.ts")),
        indoc! {
            r#"
            import { z } from 'zod';
            import { defineAgent, method, s } from '@golemcloud/golem-ts-sdk';

            export const CounterAgent = defineAgent({
                name: 'CounterAgent',
                id: { name: z.string() },
                config: {
                    value: z.boolean(),
                    secret: s.secret(z.number()),
                    apiKey: s.secret(z.string()),
                },
                methods: {
                    increment: method({
                        input: {},
                        returns: z.number(),
                        promptHint: 'Increase the count using the configured numeric secret',
                        description: 'Increases the count and returns the new value',
                    }),
                },
            });

            export const CounterAgentImpl = CounterAgent.implement({
                init: () => ({ count: 0 }),
                methods: {
                    async increment() {
                        this.count += this.config.value ? await this.config.secret.get() : 0;
                        return this.count;
                    },
                },
            });
            "#
        },
    )
    .unwrap();

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(!outputs.success_or_dump());
    assert!(outputs.stdout_contains("AGENT_SECRET_NOT_COMPATIBLE: Agent secret at path secret is not compatible with existing secret in the environment."));

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES, flag::RESET]).await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains("Reset fallback"));
}

#[test]
async fn component_level_ifs_with_multiple_agents_deploys(_tracing: &Tracing) {
    let mut ctx = TestContext::new();
    let app_name = "test-app-component-level-ifs";

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "ts"])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);

    fs::write_str(
        ctx.cwd_path_join(Path::new("src").join("counter-agent.ts")),
        indoc! {
            r#"
            import { z } from 'zod';
            import { defineAgent, method } from '@golemcloud/golem-ts-sdk';
            import { readFileSync } from 'node:fs';

            export const CounterAgent = defineAgent({
                name: 'CounterAgent',
                id: { name: z.string() },
                methods: {
                    increment: method({ input: {}, returns: z.number() }),
                    readFile: method({ input: { path: z.string() }, returns: z.string() }),
                },
            });

            export const CounterAgentImpl = CounterAgent.implement({
                init: () => ({}),
                methods: {
                    increment() {
                        return 1;
                    },
                    readFile({ path }) {
                        return readFileSync(path, 'utf8');
                    },
                },
            });
            "#
        },
    )
    .unwrap();

    fs::write_str(
        ctx.cwd_path_join(Path::new("src").join("sample-agent.ts")),
        indoc! {
            r#"
            import { z } from 'zod';
            import { defineAgent, method } from '@golemcloud/golem-ts-sdk';
            import { readFileSync } from 'node:fs';

            export const SampleAgent = defineAgent({
                name: 'SampleAgent',
                id: { name: z.string() },
                methods: {
                    sampleMethod: method({ input: {}, returns: z.number() }),
                    readFile: method({ input: { path: z.string() }, returns: z.string() }),
                },
            });

            export const SampleAgentImpl = SampleAgent.implement({
                init: () => ({}),
                methods: {
                    sampleMethod() {
                        return 1;
                    },
                    readFile({ path }) {
                        return readFileSync(path, 'utf8');
                    },
                },
            });
            "#
        },
    )
    .unwrap();

    fs::write_str(
        ctx.cwd_path_join(Path::new("src").join("main.ts")),
        indoc! {
            r#"
            export const SHARED_IFS_MARKER = 'ifs-multi-agent-marker';
            import './counter-agent.js';
            import './sample-agent.js';
            "#
        },
    )
    .unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {"
            manifestVersion: {MANIFEST_VERSION}

            app: test-app-component-level-ifs

            tools:
              bash:
                release: {{ account: builtin-tool-owner@golem.cloud, name: bash, version: '{bash_version}' }}
                filesystemAccess: allowed

            environments:
              local:
                server: local
                componentPresets: debug

            components:
              test-app-component-level-ifs:ts-main:
                templates: ts
                presets:
                  debug:
                    files:
                    - sourcePath: src/main.ts
                      targetPath: /main.ts
                      permissions: read-only
        ", MANIFEST_VERSION = versions::sdk::MANIFEST, bash_version = golem_common::model::tool::BUILTIN_BASH_TOOL_VERSION},
    )
    .unwrap();

    ctx.start_server().await;

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());
    assert!(!outputs.stderr_contains("Found duplicated IFS targets"));
    assert!(outputs.stdout_contains("CounterAgent:"));
    assert!(outputs.stdout_contains("SampleAgent:"));
    assert!(outputs.stdout_contains("/main.ts:"));

    let counter_read_main = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "CounterAgent(\"counter-1\")",
            "readFile",
            "\"/main.ts\"",
        ])
        .await;
    assert!(counter_read_main.success_or_dump());
    assert!(counter_read_main.stdout_contains("SHARED_IFS_MARKER"));
    assert!(counter_read_main.stdout_contains("ifs-multi-agent-marker"));

    let sample_read_main = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "SampleAgent(\"sample-1\")",
            "readFile",
            "\"/main.ts\"",
        ])
        .await;
    assert!(sample_read_main.success_or_dump());
    assert!(sample_read_main.stdout_contains("SHARED_IFS_MARKER"));
    assert!(sample_read_main.stdout_contains("ifs-multi-agent-marker"));

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {"
            manifestVersion: {MANIFEST_VERSION}

            app: test-app-component-level-ifs

            tools:
              bash:
                release: {{ account: builtin-tool-owner@golem.cloud, name: bash, version: '{bash_version}' }}
                filesystemAccess: allowed

            environments:
              local:
                server: local

            components:
              test-app-component-level-ifs:ts-main:
                templates: ts

            agents:
              CounterAgent:
                files:
                - sourcePath: src/main.ts
                  targetPath: /counter-main.ts
                  permissions: read-only
              SampleAgent:
                files:
                - sourcePath: src/main.ts
                  targetPath: /sample-main.ts
                  permissions: read-only
        ", MANIFEST_VERSION = versions::sdk::MANIFEST, bash_version = golem_common::model::tool::BUILTIN_BASH_TOOL_VERSION},
    )
    .unwrap();

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());
    assert!(!outputs.stderr_contains("Found duplicated IFS targets"));
    assert!(outputs.stdout_contains("/counter-main.ts:"));
    assert!(outputs.stdout_contains("/sample-main.ts:"));

    let counter_read_agent_target = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "CounterAgent(\"counter-2\")",
            "readFile",
            "\"/counter-main.ts\"",
        ])
        .await;
    assert!(counter_read_agent_target.success_or_dump());
    assert!(counter_read_agent_target.stdout_contains("SHARED_IFS_MARKER"));
    assert!(counter_read_agent_target.stdout_contains("ifs-multi-agent-marker"));

    let sample_read_agent_target = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "SampleAgent(\"sample-2\")",
            "readFile",
            "\"/sample-main.ts\"",
        ])
        .await;
    assert!(sample_read_agent_target.success_or_dump());
    assert!(sample_read_agent_target.stdout_contains("SHARED_IFS_MARKER"));
    assert!(sample_read_agent_target.stdout_contains("ifs-multi-agent-marker"));

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {"
            manifestVersion: {MANIFEST_VERSION}

            app: test-app-component-level-ifs

            tools:
              bash:
                release: {{ account: builtin-tool-owner@golem.cloud, name: bash, version: '{bash_version}' }}
                filesystemAccess: allowed

            environments:
              local:
                server: local

            components:
              test-app-component-level-ifs:ts-main:
                templates: ts

            agents:
              CounterAgent:
                files:
                - sourcePath: src/main.ts
                  targetPath: /shared.ts
                  permissions: read-only
              SampleAgent:
                files:
                - sourcePath: src/sample-agent.ts
                  targetPath: /shared.ts
                  permissions: read-only
        ", MANIFEST_VERSION = versions::sdk::MANIFEST, bash_version = golem_common::model::tool::BUILTIN_BASH_TOOL_VERSION},
    )
    .unwrap();

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());
    assert!(!outputs.stderr_contains("Found duplicated IFS targets"));
    assert!(outputs.stdout_contains("/shared.ts:"));

    let counter_read_shared = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "CounterAgent(\"counter-3\")",
            "readFile",
            "\"/shared.ts\"",
        ])
        .await;
    assert!(counter_read_shared.success_or_dump());
    assert!(counter_read_shared.stdout_contains("SHARED_IFS_MARKER"));

    let sample_read_shared = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "SampleAgent(\"sample-3\")",
            "readFile",
            "\"/shared.ts\"",
        ])
        .await;
    assert!(sample_read_shared.success_or_dump());
    assert!(sample_read_shared.stdout_contains("export const SampleAgent = defineAgent"));
}
