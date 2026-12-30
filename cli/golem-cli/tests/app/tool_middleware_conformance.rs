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

use super::{TestContext, cmd, flag};
use crate::workspace_path;
use serde_json::{Value, json};
use test_r::{test, timeout};
use uuid::Uuid;

const FIXTURE: &str = "tool-middleware-conformance";

#[derive(Clone, Copy)]
enum MergeMode {
    Omitted,
    Prepend,
    Append,
    Replace,
}

impl MergeMode {
    fn manifest_name(self) -> Option<&'static str> {
        match self {
            Self::Omitted => None,
            Self::Prepend => Some("prepend"),
            Self::Append => Some("append"),
            Self::Replace => Some("replace"),
        }
    }
}

fn installation(name: &str, label: Option<&str>) -> Value {
    let mut value = json!({
        "name": name,
        "filesystemAccess": "allowed",
    });
    if let Some(label) = label {
        value["parameters"] = json!({ "label": label });
    }
    value
}

fn prepare_fixture(ctx: &mut TestContext) {
    fs_extra::dir::copy(
        ctx.test_data_path_join(FIXTURE),
        ctx.cwd_path(),
        &fs_extra::dir::CopyOptions::new(),
    )
    .unwrap();
    ctx.cd(FIXTURE);

    let sdk = workspace_path().join("sdks/rust/golem-rust");
    ctx.add_env_var("GOLEM_RUST_PATH", sdk.to_str().unwrap());
    for component in ["middleware", "caller"] {
        let manifest = ctx.cwd_path_join(format!("{component}/Cargo.toml"));
        let contents = std::fs::read_to_string(&manifest).unwrap();
        std::fs::write(
            manifest,
            contents.replace("__GOLEM_RUST_PATH__", sdk.to_str().unwrap()),
        )
        .unwrap();
    }
}

fn configure_manifest(
    ctx: &TestContext,
    universal: &[&str],
    declaration: Option<&[&str]>,
    preset: Option<&[&str]>,
    merge_mode: MergeMode,
) {
    let path = ctx.cwd_path_join("golem.yaml");
    let mut manifest: Value =
        serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    manifest["environments"]["local"]["tools"]["middleware"] = Value::Array(
        universal
            .iter()
            .map(|label| installation("manifest-universal", Some(label)))
            .collect(),
    );

    let declaration_binding = &mut manifest["tools"]["manifest-probe"];
    match declaration {
        Some(labels) => {
            declaration_binding["middleware"] = Value::Array(
                labels
                    .iter()
                    .map(|label| installation("manifest-label-layer", Some(label)))
                    .collect(),
            );
        }
        None => {
            declaration_binding
                .as_object_mut()
                .unwrap()
                .remove("middleware");
        }
    }

    let preset_binding = &mut manifest["tools"]["manifest-probe"]["presets"]["app-env:local"];
    *preset_binding = json!({});
    match preset {
        Some(labels) => {
            preset_binding["middleware"] = Value::Array(
                labels
                    .iter()
                    .map(|label| installation("manifest-label-layer", Some(label)))
                    .collect(),
            );
        }
        None => {
            preset_binding.as_object_mut().unwrap().remove("middleware");
        }
    }
    match merge_mode.manifest_name() {
        Some(mode) => preset_binding["middlewareMergeMode"] = json!(mode),
        None => {
            preset_binding
                .as_object_mut()
                .unwrap()
                .remove("middlewareMergeMode");
        }
    }

    std::fs::write(path, serde_yaml::to_string(&manifest).unwrap()).unwrap();
}

async fn build(ctx: &mut TestContext) {
    let output = ctx.cli([flag::YES, cmd::BUILD, flag::FORCE_BUILD]).await;
    assert!(output.success_or_dump());
}

async fn deploy(ctx: &mut TestContext) {
    let output = ctx.cli([flag::YES, cmd::DEPLOY]).await;
    assert!(output.success_or_dump());
}

async fn invoke_agent(
    ctx: &mut TestContext,
    agent_type: &str,
    agent: &str,
    method: &str,
    args: &[&str],
) -> String {
    let constructor = format!("{agent_type}(\"{agent}\")");
    let output = ctx
        .cli(
            [flag::YES, cmd::AGENT, cmd::INVOKE, &constructor, method]
                .into_iter()
                .chain(args.iter().copied()),
        )
        .await;
    assert!(output.success_or_dump());
    output.stdout().collect::<Vec<_>>().join("\n")
}

async fn invoke(ctx: &mut TestContext, agent: &str, method: &str, args: &[&str]) -> String {
    invoke_agent(ctx, "MiddlewareConformanceAgent", agent, method, args).await
}

fn set_compatibility_case(ctx: &TestContext, tool: &str, middleware: &str, mode: &str) {
    let path = ctx.cwd_path_join("golem.yaml");
    let mut manifest: Value =
        serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    manifest["environments"]["local"]["deployment"]["toolCompatibilityMode"] = json!(mode);
    manifest["tools"][tool]["middleware"] = Value::Array(vec![installation(middleware, None)]);
    std::fs::write(path, serde_yaml::to_string(&manifest).unwrap()).unwrap();
}

async fn tool_get_json(ctx: &mut TestContext, tool: &str) -> Value {
    let output = ctx
        .cli([flag::FORMAT, "json", cmd::TOOL, cmd::GET, tool])
        .await;
    assert!(output.success_or_dump());
    output
        .stdout_json::<Value>()
        .into_iter()
        .next()
        .expect("tool get produced JSON")
}

#[test]
#[timeout("20m")]
async fn declaration_configuration_is_shared_by_callers_and_isolated_by_declaration() {
    let mut ctx = TestContext::new();
    prepare_fixture(&mut ctx);
    configure_manifest(&ctx, &[], Some(&["SHARED"]), None, MergeMode::Omitted);
    let path = ctx.cwd_path_join("golem.yaml");
    let mut manifest: Value =
        serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    manifest["tools"]["isolated-probe"]["middleware"] =
        Value::Array(vec![installation("manifest-label-layer", Some("ISOLATED"))]);
    manifest["agents"]["AdapterConformanceAgent"]["tools"] =
        json!(["compat-leaf", "manifest-probe"]);
    std::fs::write(path, serde_yaml::to_string(&manifest).unwrap()).unwrap();

    build(&mut ctx).await;
    ctx.start_server().await;
    deploy(&mut ctx).await;

    let caller = format!("declaration-owner-{}", Uuid::new_v4());
    let other_caller = format!("declaration-other-{}", Uuid::new_v4());
    let shared = invoke(&mut ctx, &caller, "invoke", &["\"input\""]).await;
    let other_shared = invoke_agent(
        &mut ctx,
        "AdapterConformanceAgent",
        &other_caller,
        "invoke_probe",
        &["\"input\""],
    )
    .await;
    for result in [&shared, &other_shared] {
        assert!(
            result.contains("ok:SHARED[leaf(SHARED(input))]"),
            "{result}"
        );
        assert!(!result.contains("ISOLATED"), "{result}");
    }

    // A generated client is not permission to invoke a declaration absent from the agent's tools.
    let denied = invoke(&mut ctx, &caller, "invoke_isolated", &["\"denied\""]).await;
    assert!(denied.contains("err:Rpc(Denied("), "{denied}");
    let effects = invoke(&mut ctx, &caller, "effects", &[]).await;
    assert!(effects.contains("SHARED;leaf:SHARED(input);"), "{effects}");
    assert!(!effects.contains("denied"), "{effects}");
    assert!(!effects.contains("ISOLATED"), "{effects}");

    // The operator can run the same declaration in that agent's hosted tool session.
    let constructor = format!("MiddlewareConformanceAgent(\"{caller}\")");
    let isolated = ctx
        .cli([
            flag::FORMAT,
            "json",
            cmd::TOOL,
            cmd::INVOKE,
            "--agent",
            &constructor,
            "isolated-probe",
            "--",
            "apply",
            "operator",
        ])
        .await;
    assert!(isolated.success_or_dump());
    let result = isolated.stdout_text();
    assert!(
        result.contains("ISOLATED[leaf(ISOLATED(operator))]"),
        "{result}"
    );
    assert!(!result.contains("SHARED"), "{result}");
    let effects = invoke(&mut ctx, &caller, "effects", &[]).await;
    assert!(
        effects.contains("SHARED;leaf:SHARED(input);ISOLATED;leaf:ISOLATED(operator);"),
        "{effects}"
    );
    assert!(!effects.contains("denied"), "{effects}");

    let document = isolated.stdout_json::<Value>().pop().unwrap();
    let receipt = document.get("response").unwrap_or(&document);
    let invocation_id = receipt["invocationId"].as_str().unwrap();
    let component = ctx
        .cli([
            flag::FORMAT,
            "json",
            cmd::COMPONENT,
            cmd::GET,
            "conformance:caller",
        ])
        .await;
    assert!(component.success_or_dump());
    let component = component.stdout_json::<Value>().pop().unwrap();
    let environment = component["environmentId"].as_str().unwrap();
    let url = format!(
        "{}/v1/runtime/envs/{environment}/invocations/{invocation_id}",
        ctx.worker_service_url()
    );
    let client = reqwest::Client::new();
    let before = client
        .get(&url)
        .bearer_auth(golem_client::LOCAL_WELL_KNOWN_TOKEN)
        .send()
        .await
        .unwrap();
    assert!(before.status().is_success(), "{before:?}");
    let deleted = ctx
        .cli([flag::YES, cmd::AGENT, "delete", &constructor])
        .await;
    assert!(deleted.success_or_dump());
    let after = client
        .get(&url)
        .bearer_auth(golem_client::LOCAL_WELL_KNOWN_TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(after.status(), reqwest::StatusCode::NOT_FOUND);
}

#[test]
#[timeout("20m")]
async fn manifest_middleware_merge_matrix_executes_in_live_order() {
    let mut ctx = TestContext::new();
    prepare_fixture(&mut ctx);

    struct Case {
        name: &'static str,
        declaration: Option<&'static [&'static str]>,
        preset: Option<&'static [&'static str]>,
        mode: MergeMode,
        expected_order: &'static str,
        expected_value: &'static str,
    }

    let cases = [
        Case {
            name: "omitted",
            declaration: None,
            preset: None,
            mode: MergeMode::Omitted,
            expected_order: "U1;U2;leaf:input;",
            expected_value: "ok:leaf(input)",
        },
        Case {
            name: "explicit-empty",
            declaration: Some(&[]),
            preset: None,
            mode: MergeMode::Prepend,
            expected_order: "U1;U2;leaf:input;",
            expected_value: "ok:leaf(input)",
        },
        Case {
            name: "explicit-prepend",
            declaration: Some(&["E"]),
            preset: Some(&["A"]),
            mode: MergeMode::Prepend,
            expected_order: "U1;U2;A;E;leaf:E(A(input));",
            expected_value: "ok:A[E[leaf(E(A(input)))]]",
        },
        Case {
            name: "default-prepend-duplicates",
            declaration: Some(&["E1", "E2"]),
            preset: Some(&["A1", "A2"]),
            mode: MergeMode::Omitted,
            expected_order: "U1;U2;A1;A2;E1;E2;leaf:E2(E1(A2(A1(input))));",
            expected_value: "ok:A1[A2[E1[E2[leaf(E2(E1(A2(A1(input)))))]]]]",
        },
        Case {
            name: "append",
            declaration: Some(&["E"]),
            preset: Some(&["A"]),
            mode: MergeMode::Append,
            expected_order: "U1;U2;E;A;leaf:A(E(input));",
            expected_value: "ok:E[A[leaf(A(E(input)))]]",
        },
        Case {
            name: "replace",
            declaration: Some(&["E"]),
            preset: Some(&["A"]),
            mode: MergeMode::Replace,
            expected_order: "U1;U2;A;leaf:A(input);",
            expected_value: "ok:A[leaf(A(input))]",
        },
        Case {
            name: "replace-empty-keeps-universal",
            declaration: Some(&["E"]),
            preset: Some(&[]),
            mode: MergeMode::Replace,
            expected_order: "U1;U2;leaf:input;",
            expected_value: "ok:leaf(input)",
        },
    ];

    configure_manifest(
        &ctx,
        &["U1", "U2"],
        cases[0].declaration,
        cases[0].preset,
        cases[0].mode,
    );
    build(&mut ctx).await;
    ctx.start_server().await;
    for case in cases {
        configure_manifest(
            &ctx,
            &["U1", "U2"],
            case.declaration,
            case.preset,
            case.mode,
        );
        deploy(&mut ctx).await;
        let agent = format!("{}-{}", case.name, Uuid::new_v4());
        let result = invoke(&mut ctx, &agent, "invoke", &["\"input\""]).await;
        assert!(result.contains(case.expected_value), "{result}");
        let effects = invoke(&mut ctx, &agent, "effects", &[]).await;
        assert!(effects.contains(case.expected_order), "{effects}");
    }
}

#[test]
#[timeout("20m")]
async fn universal_middleware_can_be_installed_on_one_tool_binding() {
    let mut ctx = TestContext::new();
    prepare_fixture(&mut ctx);
    configure_manifest(&ctx, &[], None, Some(&[]), MergeMode::Replace);
    let path = ctx.cwd_path_join("golem.yaml");
    let mut manifest: Value =
        serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    manifest["tools"]["manifest-probe"]["presets"]["app-env:local"]["middleware"] =
        Value::Array(vec![installation("manifest-universal", Some("SELECTIVE"))]);
    std::fs::write(path, serde_yaml::to_string(&manifest).unwrap()).unwrap();

    build(&mut ctx).await;
    ctx.start_server().await;
    deploy(&mut ctx).await;

    let agent = format!("selective-universal-{}", Uuid::new_v4());
    let selected = invoke(&mut ctx, &agent, "invoke", &["\"selected\""]).await;
    assert!(selected.contains("ok:leaf(selected)"), "{selected}");
    let unselected = invoke(&mut ctx, &agent, "invoke_compat", &["\"unselected\""]).await;
    assert!(unselected.contains("ok:leaf: unselected"), "{unselected}");
    let effects = invoke(&mut ctx, &agent, "effects", &[]).await;
    assert!(
        effects.contains("SELECTIVE;leaf:selected;compat:unselected;"),
        "{effects}"
    );
    assert_eq!(effects.matches("SELECTIVE;").count(), 1, "{effects}");
}

#[test]
#[timeout("20m")]
async fn middleware_declared_error_retry_transformation_and_replay_are_counted() {
    let mut ctx = TestContext::new();
    prepare_fixture(&mut ctx);
    configure_manifest(&ctx, &[], None, Some(&[]), MergeMode::Replace);
    let path = ctx.cwd_path_join("golem.yaml");
    let mut manifest: Value =
        serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    manifest["tools"]["manifest-probe"]["presets"]["app-env:local"]["middleware"] =
        Value::Array(vec![installation("control-retry-transform", None)]);
    std::fs::write(path, serde_yaml::to_string(&manifest).unwrap()).unwrap();

    build(&mut ctx).await;
    ctx.start_server().await;
    deploy(&mut ctx).await;
    let agent = format!("control-{}", Uuid::new_v4());
    let result = invoke(&mut ctx, &agent, "invoke", &["\"value\""]).await;
    assert!(
        result.contains("ok:transformed(reject(value))|leaf(retry(value))"),
        "{result}"
    );
    let expected = "leaf:reject(value);leaf:retry(value);";
    let effects = invoke(&mut ctx, &agent, "effects", &[]).await;
    assert!(effects.contains(expected), "{effects}");

    ctx.server_process.take().unwrap().kill().await.unwrap();
    ctx.startup_ports = None;
    ctx.start_server().await;
    let replayed = invoke(&mut ctx, &agent, "effects", &[]).await;
    assert!(replayed.contains(expected), "{replayed}");
    assert_eq!(replayed.matches("leaf:reject(value)").count(), 1);
    assert_eq!(replayed.matches("leaf:retry(value)").count(), 1);
}

#[test]
#[timeout("20m")]
async fn selected_gen_bridge_ignores_unused_remote_bindings() {
    let mut ctx = TestContext::new();
    prepare_fixture(&mut ctx);
    let path = ctx.cwd_path_join("golem.yaml");
    let mut manifest: Value =
        serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    manifest.as_object_mut().unwrap().remove("bridge");
    manifest["components"]["conformance:caller"]
        .as_object_mut()
        .unwrap()
        .remove("dependencies");
    manifest["components"]["conformance:caller"]["tools"]
        .as_array_mut()
        .unwrap()
        .push(json!("unused-remote"));
    manifest["tools"]["unused-remote"] = json!({ "release": { "releaseId": "00000000-0000-0000-0000-000000000001" }, "middleware": ["unused-remote-middleware"] });
    manifest["tools"]["middleware"]["unused-remote-middleware"] =
        json!({ "release": { "releaseId": "00000000-0000-0000-0000-000000000002" } });
    for tools in [
        None,
        Some(json!([])),
        Some(json!(["conformance:middleware"])),
    ] {
        if let Some(tools) = tools {
            manifest["bridge"] = json!({ "rust": { "internal": { "tools": tools } } });
        }
        std::fs::write(&path, serde_yaml::to_string(&manifest).unwrap()).unwrap();
        let output = ctx
            .cli([
                flag::YES,
                cmd::BUILD,
                "conformance:caller",
                "--step",
                "gen-bridge",
            ])
            .await;
        assert!(output.success_or_dump());
    }
}

#[test]
#[timeout("20m")]
async fn structural_projection_strict_rejection_and_nominal_runtime_validation() {
    let mut ctx = TestContext::new();
    prepare_fixture(&mut ctx);
    let path = ctx.cwd_path_join("golem.yaml");
    let mut manifest: Value =
        serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    manifest.as_object_mut().unwrap().remove("agents");
    manifest.as_object_mut().unwrap().remove("bridge");
    manifest["components"]["conformance:caller"]
        .as_object_mut()
        .unwrap()
        .remove("dependencies");
    std::fs::write(path, serde_yaml::to_string(&manifest).unwrap()).unwrap();
    // Standalone invocations do not need a generated client whose API changes with the presentation.
    let caller_manifest = ctx.cwd_path_join("caller/Cargo.toml");
    let contents = std::fs::read_to_string(&caller_manifest).unwrap();
    let contents = contents
        .lines()
        .filter(|line| !line.contains("-tool-guest-client ="))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(caller_manifest, contents).unwrap();
    std::fs::write(
        ctx.cwd_path_join("caller/src/lib.rs"),
        r#"use golem_rust::{agent_definition, agent_implementation};

#[agent_definition(serial = true)]
pub trait ToolInvocationOwner {
    fn new() -> Self;
}

struct ToolInvocationOwnerImpl;

#[agent_implementation]
impl ToolInvocationOwner for ToolInvocationOwnerImpl {
    fn new() -> Self {
        Self
    }
}
"#,
    )
    .unwrap();
    set_compatibility_case(
        &ctx,
        "compat-leaf",
        "structural-projection",
        "strict-equality",
    );
    build(&mut ctx).await;
    ctx.start_server().await;

    let strict = ctx.cli([flag::YES, cmd::DEPLOY]).await;
    assert!(!strict.success_or_dump());
    let strict_error = format!(
        "{}\n{}",
        strict.stdout_text(),
        strict.stderr().collect::<Vec<_>>().join("\n")
    );
    assert!(
        strict_error.contains("structural-projection"),
        "{strict_error}"
    );
    assert!(strict_error.contains("compat-leaf"), "{strict_error}");

    set_compatibility_case(
        &ctx,
        "compat-leaf",
        "structural-projection",
        "structural-subtype",
    );
    deploy(&mut ctx).await;

    let structural = ctx
        .cli([
            flag::FORMAT,
            "json",
            cmd::TOOL,
            cmd::INVOKE,
            "compat-leaf",
            "--",
            "execute",
            r#"{"kept":"visible","discarded":"outer-only"}"#,
        ])
        .await;
    assert!(structural.success_or_dump());
    let structural_text = structural.stdout_text();
    assert!(
        structural_text.contains("leaf: visible"),
        "{structural_text}"
    );
    assert!(!structural_text.contains("leafOnly"), "{structural_text}");

    set_compatibility_case(&ctx, "compat-leaf", "structural-adapter", "nominal");
    set_compatibility_case(&ctx, "nominal-leaf", "nominal-adapter", "nominal");
    deploy(&mut ctx).await;
    let nominal = ctx
        .cli([
            flag::FORMAT,
            "json",
            cmd::TOOL,
            cmd::INVOKE,
            "nominal-leaf",
            "--",
            "check",
            r#"{"middlewareValue":"invalid-for-leaf"}"#,
        ])
        .await;
    assert!(!nominal.success_or_dump());
    let nominal_error = nominal.stderr().collect::<Vec<_>>().join("\n");
    assert!(
        nominal_error.contains("middlewareValue") || nominal_error.contains("leafValue"),
        "{nominal_error}"
    );
}

#[test]
#[timeout("20m")]
async fn adapter_uses_lookup_identity_with_presented_metadata_and_generated_client() {
    let mut ctx = TestContext::new();
    prepare_fixture(&mut ctx);
    build(&mut ctx).await;
    ctx.start_server().await;
    deploy(&mut ctx).await;

    let agent = format!("adapter-{}", Uuid::new_v4());
    let constructor = format!("AdapterConformanceAgent(\"{agent}\")");
    let result = invoke_agent(
        &mut ctx,
        "AdapterConformanceAgent",
        &agent,
        "invoke",
        &["\"through-adapter\""],
    )
    .await;
    assert!(result.contains("ok:leaf: through-adapter"), "{result}");
    let help = ctx
        .cli([
            cmd::TOOL,
            cmd::INVOKE,
            "--agent",
            &constructor,
            "compat-leaf",
            "--",
            "--help",
        ])
        .await;
    assert!(help.success_or_dump());
    assert!(help.stdout_text().contains("presented-adapter"));

    let help = ctx
        .cli([
            cmd::TOOL,
            cmd::INVOKE,
            flag::FORMAT,
            "json",
            "--agent",
            &constructor,
            "compat-leaf",
            "--",
            "--help",
        ])
        .await;
    assert!(help.success_or_dump());
    let documents = help.stdout_json::<Value>();
    assert_eq!(documents.len(), 1, "{documents:?}");
    assert_eq!(documents[0]["$type"], "tool.invoke-help");
    assert!(
        documents[0]["help"]
            .as_str()
            .is_some_and(|help| help.contains("presented-adapter")),
        "{documents:?}"
    );
}

#[test]
#[timeout("20m")]
async fn typescript_adapter_uses_lookup_identity_with_presented_metadata_and_generated_client() {
    let mut ctx = TestContext::new();
    prepare_fixture(&mut ctx);
    std::fs::create_dir_all(ctx.cwd_path_join("adapter")).unwrap();
    fs_extra::dir::copy(
        ctx.cwd_path_join("middleware"),
        ctx.cwd_path_join("adapter"),
        &fs_extra::dir::CopyOptions::new().content_only(true),
    )
    .unwrap();
    let adapter_manifest = ctx.cwd_path_join("adapter/Cargo.toml");
    let contents = std::fs::read_to_string(&adapter_manifest).unwrap();
    std::fs::write(
        adapter_manifest,
        contents.replace("conformance_middleware", "conformance_adapter"),
    )
    .unwrap();
    let adapter_source = ctx.cwd_path_join("adapter/src/lib.rs");
    let contents = std::fs::read_to_string(&adapter_source).unwrap();
    std::fs::write(adapter_source, contents.replace("mod provider;", "")).unwrap();
    std::fs::write(
        ctx.cwd_path_join("middleware/src/lib.rs"),
        "mod provider;\n",
    )
    .unwrap();
    let output = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "ts",
            flag::COMPONENT_NAME,
            "conformance:typescript-consumer",
        ])
        .await;
    assert!(output.success_or_dump());

    let path = ctx.cwd_path_join("golem.yaml");
    let mut manifest: Value =
        serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    manifest["components"]["conformance:adapter"] = json!({
        "dir": "adapter",
        "templates": "rust"
    });
    for declaration in manifest["tools"]["middleware"]
        .as_object_mut()
        .unwrap()
        .values_mut()
    {
        declaration["component"] = json!("conformance:adapter");
    }
    manifest["tools"]["middleware"]["structural-adapter"]
        .as_object_mut()
        .unwrap()
        .remove("component");
    manifest["components"]["conformance:typescript-consumer"]["dependencies"]["tools"] =
        json!(["conformance:middleware/compat-leaf"]);
    manifest["components"]
        .as_object_mut()
        .unwrap()
        .remove("conformance:caller");
    manifest["environments"]
        .as_object_mut()
        .unwrap()
        .remove("cloud");
    manifest.as_object_mut().unwrap().remove("httpApi");
    manifest["tools"]["compat-leaf"]["middleware"] =
        json!([{ "name": "structural-adapter", "filesystemAccess": "allowed" }]);
    manifest["agents"] = json!({
        "TypeScriptAdapterConformanceAgent": {
            "tools": ["compat-leaf"]
        }
    });
    std::fs::write(path, serde_yaml::to_string(&manifest).unwrap()).unwrap();

    std::fs::copy(
        ctx.cwd_path_join("typescript-consumer.ts"),
        ctx.cwd_path_join("conformance-typescript-consumer/src/counter-agent.ts"),
    )
    .unwrap();
    let path = ctx.cwd_path_join("conformance-typescript-consumer/tsconfig.json");
    let mut tsconfig: Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    tsconfig["compilerOptions"]["paths"]["compat-leaf-tool-guest-client"] = json!([
        "../golem-temp/bridge-sdk/ts/internal/compat-leaf-tool-guest-client/compat-leaf-tool-guest-client.ts"
    ]);
    tsconfig["include"].as_array_mut().unwrap().extend([
        json!("src/**/*.ts"),
        json!("../golem-temp/bridge-sdk/ts/internal/compat-leaf-tool-guest-client/*.ts"),
    ]);
    std::fs::write(path, serde_json::to_string_pretty(&tsconfig).unwrap()).unwrap();

    let path = ctx.cwd_path_join("golem.yaml");
    let dependency_manifest = std::fs::read_to_string(&path).unwrap();
    let mut explicit: Value = serde_yaml::from_str(&dependency_manifest).unwrap();
    explicit["bridge"] = json!({ "ts": { "internal": { "tools": ["conformance:middleware"] } } });
    explicit["tools"]["middleware"]["structural-adapter"]["component"] =
        json!("conformance:adapter");
    std::fs::write(&path, serde_yaml::to_string(&explicit).unwrap()).unwrap();
    let missing = ctx
        .cli([
            flag::YES,
            cmd::BUILD,
            "conformance:middleware",
            "--step",
            "gen-bridge",
        ])
        .await;
    assert!(!missing.success_or_dump());
    let output = ctx
        .cli([flag::YES, cmd::BUILD, "conformance:middleware"])
        .await;
    assert!(output.success_or_dump());
    let explicit_client = std::fs::read_to_string(ctx.cwd_path_join("golem-temp/bridge-sdk/ts/internal/compat-leaf-tool-guest-client/compat-leaf-tool-guest-client.ts")).unwrap();
    assert!(
        explicit_client.contains("class PresentedAdapterClient"),
        "{explicit_client}"
    );
    std::fs::write(path, &dependency_manifest).unwrap();

    let output = ctx
        .cli([flag::YES, cmd::BUILD, "conformance:typescript-consumer"])
        .await;
    assert!(output.success_or_dump());
    let generated = std::fs::read_to_string(ctx.cwd_path_join(
        "golem-temp/bridge-sdk/ts/internal/compat-leaf-tool-guest-client/compat-leaf-tool-guest-client.ts",
    ))
    .unwrap();
    assert!(
        generated.contains("class PresentedAdapterClient"),
        "{generated}"
    );
    assert!(
        generated.contains("base.createToolClientRuntime(\"compat-leaf\")"),
        "{generated}"
    );
    assert!(generated.contains("export type CompatInput"), "{generated}");
    assert!(
        generated.contains("export type CompatOutput"),
        "{generated}"
    );

    // A dependency-only provider must not activate its component matcher, even in
    // a request that also matches an explicitly selected component.
    let path = ctx.cwd_path_join("golem.yaml");
    let mut scoped: Value = serde_yaml::from_str(&dependency_manifest).unwrap();
    scoped["tools"]["middleware"]["structural-adapter"]["component"] = json!("conformance:adapter");
    scoped["bridge"] = json!({ "ts": { "internal": {
        "tools": ["conformance:middleware", "conformance:typescript-consumer"]
    } } });
    scoped["components"]["conformance:unused-adapter"] =
        json!({ "componentWasm": "unused-adapter.wasm" });
    scoped["tools"]["middleware"]["unused-adapter"] =
        json!({ "component": "conformance:unused-adapter" });
    scoped["tools"]["manifest-probe"]["middleware"] = json!(["unused-adapter"]);
    std::fs::write(&path, serde_yaml::to_string(&scoped).unwrap()).unwrap();
    let output = ctx
        .cli([flag::YES, cmd::BUILD, "conformance:typescript-consumer"])
        .await;
    assert!(output.success_or_dump());
    let output = ctx
        .cli([flag::YES, cmd::BUILD, "conformance:middleware"])
        .await;
    let diagnostic = format!(
        "{}\n{}",
        output.stdout_text(),
        output.stderr().collect::<Vec<_>>().join("\n")
    );
    assert!(!output.success_or_dump());
    assert!(diagnostic.contains("unused-adapter.wasm"), "{diagnostic}");
    std::fs::write(path, &dependency_manifest).unwrap();

    ctx.start_server().await;
    let output = ctx.cli([flag::YES, cmd::DEPLOY]).await;
    assert!(output.success_or_dump());
    let agent = format!("typescript-adapter-{}", Uuid::new_v4());
    let result = invoke_agent(
        &mut ctx,
        "TypeScriptAdapterConformanceAgent",
        &agent,
        "invoke",
        &["\"through-adapter\""],
    )
    .await;
    assert!(result.contains("ok:leaf: through-adapter"), "{result}");

    let adapter_source = ctx.cwd_path_join("adapter/src/lib.rs");
    let source = std::fs::read_to_string(&adapter_source).unwrap();
    let source = source.replace(
        "pub trait PresentedAdapter {\n        async fn execute(&self, input: CompatInput) -> Result<CompatOutput, CompatError>;",
        "pub trait PresentedAdapter {\n        async fn execute(&self, input: CompatInput) -> Result<CompatOutput, CompatError>;\n        async fn refresh(&self, input: CompatInput) -> Result<CompatOutput, CompatError>;",
    ).replace(
        "underlying.execute(input).await\n    }\n}\n\npub mod projected_compat",
        "underlying.execute(input).await\n    }\n    async fn refresh(\n        &self,\n        underlying: &expected_compat::CompatLeafUnderlying,\n        input: presented_compat::CompatInput,\n    ) -> Result<presented_compat::CompatOutput, ToolInvokeError<presented_compat::CompatError>> {\n        underlying.execute(input).await\n    }\n}\n\npub mod projected_compat",
    );
    assert!(source.contains("async fn refresh"));
    std::fs::write(adapter_source, source).unwrap();
    let output = ctx
        .cli([flag::YES, cmd::BUILD, "conformance:typescript-consumer"])
        .await;
    assert!(output.success_or_dump());
    let generated = std::fs::read_to_string(ctx.cwd_path_join(
        "golem-temp/bridge-sdk/ts/internal/compat-leaf-tool-guest-client/compat-leaf-tool-guest-client.ts",
    )).unwrap();
    assert!(generated.contains("refresh("), "{generated}");

    let adapter_source = ctx.cwd_path_join("adapter/src/lib.rs");
    let source = std::fs::read_to_string(&adapter_source)
        .unwrap()
        .replace("async fn refresh(", "async fn refresh_again(");
    std::fs::write(adapter_source, source).unwrap();
    let output = ctx
        .cli([
            flag::YES,
            cmd::BUILD,
            "conformance:adapter",
            "--step",
            "build",
        ])
        .await;
    assert!(output.success_or_dump());
    let output = ctx
        .cli([
            flag::YES,
            cmd::BUILD,
            "conformance:typescript-consumer",
            "--step",
            "gen-bridge",
        ])
        .await;
    assert!(output.success_or_dump());
    let generated = std::fs::read_to_string(ctx.cwd_path_join("golem-temp/bridge-sdk/ts/internal/compat-leaf-tool-guest-client/compat-leaf-tool-guest-client.ts")).unwrap();
    assert!(generated.contains("async refresh_again("), "{generated}");
    assert!(!generated.contains("async refresh("), "{generated}");
    std::fs::remove_file(ctx.component_wasm("conformance:adapter", None).await).unwrap();
    let output = ctx
        .cli([
            flag::YES,
            cmd::BUILD,
            "conformance:adapter",
            "--step",
            "build",
        ])
        .await;
    assert!(output.success_or_dump());
    let output = ctx
        .cli([
            flag::YES,
            cmd::BUILD,
            "conformance:typescript-consumer",
            "--step",
            "gen-bridge",
        ])
        .await;
    assert!(output.success_or_dump());

    let path = ctx.cwd_path_join("golem.yaml");
    let mut manifest: Value =
        serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    manifest["tools"]["compat-leaf"]["presets"]["app-env:local"] = json!({
        "middleware": [],
        "middlewareMergeMode": "replace"
    });
    std::fs::write(path, serde_yaml::to_string(&manifest).unwrap()).unwrap();
    let output = ctx.cli([flag::YES, cmd::BUILD, flag::FORCE_BUILD]).await;
    let diagnostic = format!(
        "{}\n{}",
        output.stdout_text(),
        output.stderr().collect::<Vec<_>>().join("\n")
    );
    assert!(!output.success_or_dump());
    // Removing the declaration's adapter regenerates the raw client, so source that still
    // imports the presented client must not compile against stale generated metadata.
    for expected in ["PresentedAdapterClient", "compat-leaf-tool-guest-client"] {
        assert!(diagnostic.contains(expected), "{diagnostic}");
    }
    let generated = std::fs::read_to_string(ctx.cwd_path_join(
        "golem-temp/bridge-sdk/ts/internal/compat-leaf-tool-guest-client/compat-leaf-tool-guest-client.ts",
    )).unwrap();
    assert!(
        !generated.contains("export class PresentedAdapterClient"),
        "{generated}"
    );

    let path = ctx.cwd_path_join("golem.yaml");
    manifest["tools"]["compat-leaf"]["presets"]["app-env:local"] = json!({});
    manifest["components"]["conformance:adapter"]["dependencies"]["agents"] =
        json!(["conformance:typescript-consumer/TypeScriptAdapterConformanceAgent"]);
    std::fs::write(path, serde_yaml::to_string(&manifest).unwrap()).unwrap();
    let output = ctx
        .cli([flag::YES, cmd::BUILD, "conformance:typescript-consumer"])
        .await;
    let diagnostic = format!(
        "{}\n{}",
        output.stdout_text(),
        output.stderr().collect::<Vec<_>>().join("\n")
    );
    assert!(!output.success_or_dump());
    for expected in [
        "cycle",
        "middleware",
        "conformance:adapter",
        "conformance:typescript-consumer",
    ] {
        assert!(diagnostic.contains(expected), "{diagnostic}");
    }
}

#[test]
#[timeout("20m")]
async fn universal_middleware_preserves_complete_discovery_metadata() {
    let mut ctx = TestContext::new();
    prepare_fixture(&mut ctx);
    configure_manifest(&ctx, &[], None, Some(&[]), MergeMode::Replace);
    build(&mut ctx).await;
    ctx.start_server().await;
    deploy(&mut ctx).await;
    let before = tool_get_json(&mut ctx, "manifest-probe").await;

    configure_manifest(&ctx, &["TRANSPARENT"], None, Some(&[]), MergeMode::Replace);
    deploy(&mut ctx).await;
    let after = tool_get_json(&mut ctx, "manifest-probe").await;
    assert_eq!(
        before["tool"]["definition"], after["tool"]["definition"],
        "universal middleware changed discovery metadata"
    );

    let agent = format!("transparent-{}", Uuid::new_v4());
    let result = invoke(&mut ctx, &agent, "invoke", &["\"metadata\""]).await;
    assert!(result.contains("ok:leaf(metadata)"), "{result}");
    let effects = invoke(&mut ctx, &agent, "effects", &[]).await;
    assert!(effects.contains("TRANSPARENT;leaf:metadata;"), "{effects}");
}
