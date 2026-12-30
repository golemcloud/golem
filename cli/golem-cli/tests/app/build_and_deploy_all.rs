use crate::Tracing;
use crate::app::{TestContext, cmd, flag};

use golem_cli::app::template::TemplateListView;
use golem_cli::bridge_gen::BridgeMode;
use golem_cli::fs;
use golem_cli::model::agent::AgentTypeListView;
use golem_cli::model::app::BridgeSdkTargetKind;
use golem_cli::model::language::GuestLanguage;
use std::collections::BTreeSet;
use strum::IntoEnumIterator;
use test_r::{inherit_test_dep, test};

inherit_test_dep!(Tracing);

#[test]
async fn build_and_deploy_all_templates_for_ts() {
    build_and_deploy_all_templates_for_lang(GuestLanguage::TypeScript).await;
}

#[test]
async fn build_and_deploy_all_templates_for_effect() {
    build_and_deploy_all_templates_for_lang(GuestLanguage::Effect).await;
}

#[test]
async fn build_and_deploy_all_templates_for_scala() {
    build_and_deploy_all_templates_for_lang(GuestLanguage::Scala).await;
}

#[test]
async fn build_and_deploy_all_templates_for_rust() {
    build_and_deploy_all_templates_for_lang(GuestLanguage::Rust).await;
}

#[test]
#[test_r::timeout("15 minutes")]
async fn rust_template_rejects_a_refcell_borrow_across_await() {
    let mut ctx = TestContext::new();
    fs::create_dir_all(ctx.cwd_path_join("rust-refcell-lint")).unwrap();
    ctx.cd("rust-refcell-lint");
    let outputs = ctx
        .cli([flag::YES, cmd::NEW, ".", flag::TEMPLATE, "rust"])
        .await;
    assert!(outputs.success_or_dump());
    let root = ctx.cwd_path().to_path_buf();
    tokio::task::spawn_blocking(move || {
        let source = root.join("src/lib.rs");
        let check = |body: &str| {
            fs::write(
                &source,
                format!("pub async fn change(value: &std::cell::RefCell<u32>) {{ {body} }}"),
            )
            .unwrap();
            std::process::Command::new("cargo")
                .args(["clippy", "--target", "wasm32-wasip2"])
                .env(
                    "CARGO_TARGET_DIR",
                    crate::workspace_path().join("sdks/rust/target"),
                )
                .current_dir(&root)
                .output()
                .expect("cargo clippy")
        };
        let bad = check(
            "let mut borrow = value.borrow_mut(); \
             std::future::pending::<()>().await; *borrow += 1;",
        );
        let diagnostic = String::from_utf8_lossy(&bad.stderr);
        assert!(!bad.status.success(), "{diagnostic}");
        assert!(
            diagnostic.contains("await_holding_refcell_ref"),
            "{diagnostic}"
        );

        let good = check(
            "{ let mut borrow = value.borrow_mut(); *borrow += 1; } \
             std::future::pending::<()>().await;",
        );
        assert!(
            good.status.success(),
            "{}",
            String::from_utf8_lossy(&good.stderr)
        );
    })
    .await
    .unwrap();
}

#[test]
async fn build_and_deploy_all_templates_for_moonbit() {
    build_and_deploy_all_templates_for_lang(GuestLanguage::MoonBit).await;
}

#[test]
async fn build_and_deploy_all_templates_for_go() {
    build_and_deploy_all_templates_for_lang(GuestLanguage::Go).await;
}

async fn build_and_deploy_all_templates_for_lang(language: GuestLanguage) {
    let mut ctx = TestContext::new();
    ctx.add_env_var("DURABLE_STREAM_TOKEN", "integration-test-capability");
    let outputs = ctx.cli([cmd::TEMPLATES, flag::FORMAT, "json"]).await;
    assert!(outputs.success_or_dump());

    let templates = outputs
        .stdout_json::<TemplateListView>()
        .into_iter()
        .flat_map(|view| view.templates)
        .filter(|template| template.language == language)
        .map(|template| template.name)
        .collect::<Vec<_>>();

    ctx.start_server().await;
    let root = ctx.cwd_path().to_path_buf();
    for template in templates {
        ctx.cd(&root);
        build_and_deploy_template(&mut ctx, &template).await;
    }
}

async fn build_and_deploy_template(ctx: &mut TestContext, template: &str) {
    let app_name = format!("template-{}", template.replace('/', "-"));
    fs::create_dir_all(ctx.cwd_path_join(&app_name)).unwrap();
    ctx.cd(app_name);

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, ".", flag::TEMPLATE, template])
        .await;
    assert!(outputs.success_or_dump());

    let outputs = ctx.cli([flag::YES, cmd::BUILD]).await;
    assert!(outputs.success_or_dump());

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    let outputs = ctx
        .cli([cmd::AGENT_TYPE, cmd::LIST, flag::FORMAT, "json"])
        .await;
    let deployed_agent_types = outputs
        .stdout_json::<AgentTypeListView>()
        .into_iter()
        .flat_map(|view| view.agent_types)
        .collect::<Vec<_>>();

    let example = template.split_once('/').map_or("default", |(_, name)| name);
    let expected_names: &[&str] = match example {
        "default" => &["CounterAgent"],
        "json" => &["TaskAgent"],
        "snapshotting" => &["CounterWithSnapshotAgent"],
        "human-in-the-loop" => &["HumanAgent", "WorkflowAgent"],
        "streaming" => &["StreamingAgent"],
        "counter-arktype" => &["CounterArktype"],
        "counter-valibot" => &["CounterValibot"],
        _ => panic!("unexpected public template: {template}"),
    };
    assert_eq!(
        deployed_agent_types
            .iter()
            .map(|agent| agent.agent_type.type_name.as_str())
            .collect::<BTreeSet<_>>(),
        expected_names.iter().copied().collect::<BTreeSet<_>>(),
        "agent names for {template}"
    );

    if example == "default" {
        let counter = "CounterAgent(\"template-test\")";
        for (method, args, expected) in [
            ("increment", vec![], Some("1")),
            ("add", vec!["7"], Some("8")),
            ("value", vec![], Some("8")),
            ("reset", vec![], None),
            ("value", vec![], Some("0")),
        ] {
            let outputs = ctx
                .cli([vec![cmd::AGENT, cmd::INVOKE, counter, method], args].concat())
                .await;
            assert!(outputs.success_or_dump());
            if let Some(expected) = expected {
                assert!(outputs.stdout_contains_ordered(["Invocation result", expected]));
            }
        }
        let output = ctx
            .cli_with_input(
                [
                    "ssh",
                    counter,
                    "-c",
                    "printf template-bash > template-check.txt; cat template-check.txt",
                ],
                b"",
            )
            .await;
        assert_eq!(output.exit_code(), Some(0), "{}", output.stderr_text());
        assert_eq!(output.stdout_text(), "template-bash");
    }

    if example == "human-in-the-loop" {
        let workflow = "WorkflowAgent(\"report-q3\")";
        let human = "HumanAgent(\"alice\")";
        let snake_case = template.starts_with("rust/") || template.starts_with("moonbit/");
        let (list, decide) = if snake_case {
            ("list_pending_approvals", "decide_approval")
        } else {
            ("listPendingApprovals", "decideApproval")
        };
        let outputs = ctx
            .cli([
                cmd::AGENT,
                cmd::INVOKE,
                "--trigger",
                "--idempotency-key",
                "approval",
                workflow,
                "start",
                "\"alice\"",
            ])
            .await;
        assert!(outputs.success_or_dump());

        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            loop {
                let outputs = ctx.cli([cmd::AGENT, cmd::INVOKE, human, list]).await;
                assert!(outputs.success_or_dump());
                if outputs.stdout_contains("report-q3") {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        })
        .await
        .expect("the workflow did not register its constructor ID for approval");

        let outputs = ctx
            .cli([
                cmd::AGENT,
                cmd::INVOKE,
                human,
                decide,
                "\"report-q3\"",
                "\"approved\"",
            ])
            .await;
        assert!(outputs.success_or_dump());
        assert!(outputs.stdout_contains("Workflow report-q3 was approved"));

        let outputs = ctx
            .cli([
                cmd::AGENT,
                cmd::INVOKE,
                "--idempotency-key",
                "approval",
                workflow,
                "start",
                "\"alice\"",
            ])
            .await;
        assert!(outputs.success_or_dump());
        assert!(outputs.stdout_contains("Workflow report-q3 was approved"));
    }

    // Checking bridge SDK generation for all agents and languages, one by one
    let mut failed_bridge_sdks = vec![];
    for language in GuestLanguage::iter()
        .filter(|language| BridgeSdkTargetKind::Agent.supports(BridgeMode::External, *language))
    {
        for deployed_agent_type in &deployed_agent_types {
            let output = ctx
                .cli([
                    flag::YES,
                    cmd::GENERATE_BRIDGE,
                    flag::LANGUAGE,
                    language.id(),
                    flag::AGENT_TYPE_NAME,
                    deployed_agent_type.agent_type.type_name.as_str(),
                ])
                .await;
            if !output.success() {
                failed_bridge_sdks.push((
                    deployed_agent_type.agent_type.type_name.as_str(),
                    language.id(),
                    output.stderr().map(|s| s.to_string()).collect::<Vec<_>>(),
                ));
            }
        }
    }

    assert!(
        failed_bridge_sdks.is_empty(),
        "Failed SDKs:\n{:#?}",
        failed_bridge_sdks
    );
}

// Verifies that a Scala application created with a single template (flat layout)
// can be transformed into a multi-component layout by adding a second Scala
// component, and that the resulting application still builds.
#[test]
async fn scala_single_to_multi_component_upgrade_builds() {
    single_to_multi_component_upgrade_builds_for_lang(GuestLanguage::Scala).await;
}

// Verifies that a MoonBit application created with a single template (flat layout)
// can be transformed into a multi-component layout by adding a second MoonBit
// component, and that the resulting application still builds.
#[test]
async fn moonbit_single_to_multi_component_upgrade_builds() {
    single_to_multi_component_upgrade_builds_for_lang(GuestLanguage::MoonBit).await;
}

#[test]
async fn moonbit_root_and_nested_components_run_their_own_implementations() {
    use golem_cli::model::component::ComponentGetView;
    use golem_cli::model::invoke_result_view::InvokeResultView;
    use golem_common::schema::render::to_json_value;

    let mut ctx = TestContext::new();
    fs::create_dir_all(ctx.cwd_path_join("moonbit-package-selection")).unwrap();
    ctx.cd("moonbit-package-selection");
    let output = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "moonbit",
            flag::COMPONENT_NAME,
            "other-ns:first",
        ])
        .await;
    assert!(output.success_or_dump());

    let package = fs::read_to_string(ctx.cwd_path_join("moon.pkg")).unwrap();
    let source = fs::read_to_string(ctx.cwd_path_join("counter.mbt")).unwrap();
    for (dir, agent, initial) in [
        ("", "FirstCounter", 17),
        ("nested/second", "SecondCounter", 43),
    ] {
        fs::create_dir_all(ctx.cwd_path_join(dir)).unwrap();
        fs::write(ctx.cwd_path_join(dir).join("moon.pkg"), &package).unwrap();
        fs::write(
            ctx.cwd_path_join(dir).join("counter.mbt"),
            source
                .replace("CounterAgent", agent)
                .replace("value: 0", &format!("value: {initial}")),
        )
        .unwrap();
    }
    fs::write(
        ctx.cwd_path_join("golem.yaml"),
        indoc::formatdoc!(
            r#"
            manifestVersion: {version}
            app: moonbit-package-selection
            tools:
              bash:
                release: {{ account: builtin-tool-owner@golem.cloud, name: bash, version: "{bash_version}" }}
                filesystemAccess: allowed
            environments:
              local:
                server: local
                componentPresets: debug
            components:
              other-ns:first:
                dir: ""
                templates: moonbit
              other-ns:second:
                dir: nested/second
                templates: moonbit
            "#,
            version = golem_cli::versions::sdk::MANIFEST,
            bash_version = golem_common::model::tool::BUILTIN_BASH_TOOL_VERSION
        ),
    )
    .unwrap();

    ctx.start_server().await;
    for preset in ["debug", "release"] {
        let output = ctx.cli([flag::YES, "-P", preset, cmd::DEPLOY]).await;
        assert!(output.success_or_dump());
        for (component, agent, initial) in [
            ("other-ns:first", "FirstCounter", 17),
            ("other-ns:second", "SecondCounter", 43),
        ] {
            let output = ctx
                .cli([cmd::COMPONENT, cmd::GET, component, flag::FORMAT, "json"])
                .await;
            assert!(output.success_or_dump());
            let components = output.stdout_json::<ComponentGetView>();
            assert_eq!(components.len(), 1);
            assert_eq!(
                components[0]
                    .0
                    .agent_types
                    .iter()
                    .map(|agent| agent.type_name.as_str())
                    .collect::<Vec<_>>(),
                [agent],
                "agent type in {component} ({preset})"
            );
            let key = format!("{agent}(\"{preset}\")");
            for (method, expected) in [("value", initial), ("increment", initial + 1)] {
                let output = ctx
                    .cli([
                        cmd::AGENT,
                        cmd::INVOKE,
                        "--no-stream",
                        &key,
                        method,
                        flag::FORMAT,
                        "json",
                    ])
                    .await;
                assert!(output.success_or_dump());
                let results = output.stdout_json::<InvokeResultView>();
                assert_eq!(results.len(), 1);
                let value = results[0].result_json.as_ref().unwrap();
                assert_eq!(
                    to_json_value(value.graph(), value.root_type(), value.value()).unwrap(),
                    serde_json::json!(expected.to_string()),
                    "{agent}.{method} in {preset}"
                );
            }
        }
    }
}

async fn single_to_multi_component_upgrade_builds_for_lang(language: GuestLanguage) {
    let mut ctx = TestContext::new();

    let app_name = format!("single-to-multi-{}", language.id());
    let second_component = format!("{}:{}-second", app_name, language.id());

    fs::create_dir_all(ctx.cwd_path_join(&app_name)).unwrap();
    ctx.cd(&app_name);

    // Step 1: create a flat single-component application from the language's
    // default template. After this call, sources should live at the app root.
    let outputs = ctx
        .cli([flag::YES, cmd::NEW, ".", flag::TEMPLATE, language.id()])
        .await;
    assert!(outputs.success_or_dump());

    // Verify the layout is actually flat: the component sources are at the
    // application root, not in a nested directory.
    assert_flat_layout(ctx.cwd_path(), language);

    // Step 2: add a second component using the same default template. This
    // forces the existing component to be promoted from a flat layout into
    // its own subdirectory (multi-component layout).
    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            language.id(),
            flag::COMPONENT_NAME,
            &second_component,
        ])
        .await;
    assert!(outputs.success_or_dump());

    // Verify the layout is now multi-component: sources are no longer at the
    // application root.
    assert_multi_component_layout(ctx.cwd_path(), language);

    // Step 3: verify the upgraded application still builds.
    let outputs = ctx.cli([cmd::BUILD]).await;
    assert!(outputs.success_or_dump());
}

fn assert_flat_layout(app_root: &std::path::Path, language: GuestLanguage) {
    match language {
        GuestLanguage::Scala => {
            assert!(
                app_root.join("src").join("main").join("scala").exists(),
                "expected flat Scala layout: src/main/scala/ should exist at the app root"
            );
            assert!(
                app_root.join("build.sbt").exists(),
                "expected flat Scala layout: build.sbt should exist at the app root"
            );
        }
        GuestLanguage::MoonBit => {
            assert!(
                app_root.join("moon.pkg").exists(),
                "expected flat MoonBit layout: moon.pkg should exist at the app root"
            );
            let has_mbt_at_root = std::fs::read_dir(app_root)
                .unwrap()
                .filter_map(|e| e.ok())
                .any(|e| e.path().extension().and_then(|x| x.to_str()) == Some("mbt"));
            assert!(
                has_mbt_at_root,
                "expected flat MoonBit layout: at least one *.mbt file should exist at the app root"
            );
        }
        _ => {}
    }
}

fn assert_multi_component_layout(app_root: &std::path::Path, language: GuestLanguage) {
    match language {
        GuestLanguage::Scala => {
            assert!(
                !app_root.join("src").join("main").join("scala").exists(),
                "expected multi-component Scala layout: src/main/scala/ should no longer be at the app root"
            );
            // build.sbt MUST stay at the app root; it declares ThisBuild settings
            // and pairs with project/build.properties + project/plugins.sbt.
            assert!(
                app_root.join("build.sbt").exists(),
                "expected multi-component Scala layout: build.sbt should remain at the app root"
            );
            assert!(
                app_root.join("project").join("build.properties").exists(),
                "expected multi-component Scala layout: project/build.properties should remain at the app root"
            );
        }
        GuestLanguage::MoonBit => {
            assert!(
                !app_root.join("moon.pkg").exists(),
                "expected multi-component MoonBit layout: moon.pkg should no longer be at the app root"
            );
            let has_mbt_at_root = std::fs::read_dir(app_root)
                .unwrap()
                .filter_map(|e| e.ok())
                .any(|e| e.path().extension().and_then(|x| x.to_str()) == Some("mbt"));
            assert!(
                !has_mbt_at_root,
                "expected multi-component MoonBit layout: no *.mbt files should remain at the app root"
            );
            // moon.mod MUST stay at the app root; it is the module-level
            // descriptor and pairs with the per-package moon.pkg files.
            assert!(
                app_root.join("moon.mod").exists(),
                "expected multi-component MoonBit layout: moon.mod should remain at the app root"
            );
        }
        GuestLanguage::Go => {
            // Unlike Scala/MoonBit, NOTHING stays behind: each Go component is
            // its own module, and componentize-go only resolves the SDK's WIT
            // when it runs from a module root.
            assert!(
                !app_root.join("go.mod").exists(),
                "expected multi-component Go layout: go.mod should no longer be at the app root"
            );
            let has_go_at_root = std::fs::read_dir(app_root)
                .unwrap()
                .filter_map(|e| e.ok())
                .any(|e| e.path().extension().and_then(|x| x.to_str()) == Some("go"));
            assert!(
                !has_go_at_root,
                "expected multi-component Go layout: no *.go files should remain at the app root"
            );
        }
        _ => {}
    }
}

// Agent type names are unique across an environment, not just within a component.
// Keep the public templates consistent and rename colliding generated fixtures here.
#[test]
async fn build_mixed_language_app() {
    let mut ctx = TestContext::new();
    ctx.add_env_var("DURABLE_STREAM_TOKEN", "integration-test-capability");

    let app_name = "mixed-lang-templates-app";

    fs::create_dir_all(ctx.cwd_path_join(app_name)).unwrap();
    ctx.cd(app_name);

    for template in &[
        "ts/human-in-the-loop",
        "rust/json",
        "rust/snapshotting",
        "scala",
        "effect/streaming",
    ] {
        let outputs = ctx
            .cli([flag::YES, cmd::NEW, ".", flag::TEMPLATE, template])
            .await;
        assert!(outputs.success_or_dump());
    }

    // MoonBit default also uses CounterAgent (same as Scala), so give it an
    // explicit component name and rename the agent type to avoid the collision.
    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "moonbit",
            flag::COMPONENT_NAME,
            "mixed-lang-templates-app:moonbit",
        ])
        .await;
    assert!(outputs.success_or_dump());

    for file in &["moonbit/counter.mbt", "golem.yaml"] {
        let path = ctx.cwd_path_join(file);
        let content = fs::read_to_string(&path).unwrap();
        fs::write(&path, content.replace("CounterAgent", "MoonbitCounter")).unwrap();
    }

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "go",
            flag::COMPONENT_NAME,
            "mixed-lang-templates-app:go",
        ])
        .await;
    assert!(outputs.success_or_dump());

    for file in &["go/agents/counter/counter.go", "golem.yaml"] {
        let path = ctx.cwd_path_join(file);
        let content = fs::read_to_string(&path).unwrap();
        fs::write(
            &path,
            content
                .replace("CounterAgent", "GoCounter")
                .replace("/counters/{name}", "/go-counters/{name}"),
        )
        .unwrap();
    }

    let outputs = ctx.cli([flag::YES, cmd::BUILD]).await;
    assert!(outputs.success_or_dump());

    ctx.start_server().await;

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    let outputs = ctx
        .cli([cmd::AGENT_TYPE, cmd::LIST, flag::FORMAT, "json"])
        .await;
    assert!(outputs.success_or_dump());
    let views = outputs.stdout_json::<AgentTypeListView>();
    assert_eq!(
        views
            .iter()
            .flat_map(|view| &view.agent_types)
            .map(|agent| agent.agent_type.type_name.as_str())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([
            "CounterAgent",
            "CounterWithSnapshotAgent",
            "GoCounter",
            "HumanAgent",
            "MoonbitCounter",
            "StreamingAgent",
            "TaskAgent",
            "WorkflowAgent",
        ])
    );

    for agent_type in [
        "CounterAgent",
        "CounterWithSnapshotAgent",
        "GoCounter",
        "MoonbitCounter",
    ] {
        let counter = format!("{agent_type}(\"mixed-language-test\")");
        for (method, expected) in [("increment", "1"), ("increment", "2"), ("value", "2")] {
            let outputs = ctx.cli([cmd::AGENT, cmd::INVOKE, &counter, method]).await;
            assert!(outputs.success_or_dump());
            assert!(outputs.stdout_contains_ordered(["Invocation result", expected]));
        }
    }
}

// Verifies that Go templates can be added after the first build, whose
// `go mod tidy` has rewritten go.mod and go.sum: an agent template to the
// existing component, then a second component, which also moves the first into
// its own directory. The application builds after each step, and a rebuild with
// no change does not run tidy.
#[test]
async fn go_templates_added_after_a_build_build() {
    let mut ctx = TestContext::new();
    let app_name = "go-templates-after-build";
    let second_component = format!("{app_name}:go-second");

    fs::create_dir_all(ctx.cwd_path_join(app_name)).unwrap();
    ctx.cd(app_name);

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, ".", flag::TEMPLATE, "go"])
        .await;
    assert!(outputs.success_or_dump());
    let outputs = ctx.cli([flag::YES, cmd::BUILD]).await;
    assert!(outputs.success_or_dump());

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, ".", flag::TEMPLATE, "go/json"])
        .await;
    assert!(outputs.success_or_dump());
    let outputs = ctx.cli([flag::YES, cmd::BUILD]).await;
    assert!(outputs.success_or_dump());

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "go",
            flag::COMPONENT_NAME,
            &second_component,
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert_multi_component_layout(ctx.cwd_path(), GuestLanguage::Go);
    let outputs = ctx.cli([flag::YES, cmd::BUILD]).await;
    assert!(outputs.success_or_dump());

    // Nothing changed since: the build does not run go mod tidy again, so
    // nothing a build writes counts as a change to the module's sources.
    let outputs = ctx.cli([flag::YES, cmd::BUILD]).await;
    assert!(outputs.success_or_dump());
    assert!(!outputs.stdout_contains("go mod tidy"));
}
