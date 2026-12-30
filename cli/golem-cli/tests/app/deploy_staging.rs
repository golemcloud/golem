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
use crate::app::{Output, TestContext, cmd, flag};
use golem_cli::{fs, versions};
use golem_common::model::tool::BUILTIN_BASH_TOOL_VERSION as BASH_VERSION;
use indoc::formatdoc;
use serde::Deserialize;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(Tracing);

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeployPlanView {
    #[serde(rename = "$type")]
    kind: String,
    deployment_version: Option<String>,
}

#[cfg(not(windows))]
mod platform {
    pub(super) fn app_root(path: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
        std::fs::canonicalize(path)
    }
}

#[cfg(windows)]
mod platform {
    pub(super) fn app_root(path: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
        Ok(path.to_path_buf())
    }
}

#[test]
#[timeout("15 minutes")]
async fn installed_agent_calls_tools_as_the_installer() -> anyhow::Result<()> {
    use super::remote_releases::{
        create_app_and_environment, create_registry_user, registry_client,
    };
    use serde_json::Value;

    let mut ctx = TestContext::new();
    ctx.start_server().await;
    let url = format!("http://localhost:{}", ctx.router_port()).parse()?;
    let admin = registry_client(&url, golem_client::LOCAL_WELL_KNOWN_TOKEN);
    let publisher = create_registry_user(&admin, &url, "agent-publisher").await?;
    let installer = create_registry_user(&admin, &url, "agent-installer").await?;
    let (publisher_app, publisher_env) =
        create_app_and_environment(&publisher, "publisher").await?;
    let (installer_app, installer_env) =
        create_app_and_environment(&installer, "installer").await?;
    assert_ne!(publisher_env.id, installer_env.id);

    let manifest = |app: &str, env: &str, token: &str, component_preset: &str| {
        formatdoc! {r#"
            manifestVersion: {version}
            app: {app}
            environments:
              {env}:
                server:
                  url: {url}
                  workerUrl: {url}
                  allowInsecure: true
                  auth:
                    staticToken: {token:?}
            {component_preset}    tools:
                  defaults: []
        "#, version = versions::sdk::MANIFEST}
    };

    assert!(
        ctx.cli([
            flag::YES,
            cmd::NEW,
            "agent-publisher",
            flag::TEMPLATE,
            "rust"
        ])
        .await
        .success_or_dump()
    );
    ctx.cd("agent-publisher");
    let source = format!(
        "{}{}",
        manifest(
            &publisher_app.name.0,
            &publisher_env.name.0,
            publisher.token.secret(),
            "    componentPresets: debug\n",
        ),
        indoc::indoc! {r#"
        package:
          name: installed-agent
          version: 1.0.0
          calls: [InstalledPrincipalAgent]
        components:
          agent-publisher:rust-main:
            dir: .
            templates: rust
        agents:
          InstalledPrincipalAgent:
            files:
              - sourcePath: ./instructions.txt
                targetPath: /publisher.txt
            env:
              PACKAGE_MARKER: from-package
              INSTALLER_MARKER: from-publisher
        tools:
          principal-probe: {}
    "#}
    );
    fs::write_str(ctx.cwd_path_join("golem.yaml"), &source)?;
    fs::write_str(ctx.cwd_path_join("instructions.txt"), "publisher bytes")?;
    fs::write_str(
        ctx.cwd_path_join("src/counter_agent.rs"),
        indoc::indoc! {r#"
        use golem_rust::{agent_definition, agent_implementation, tool_definition, tool_implementation};
        use golem_rust::agentic::Principal;

        #[agent_definition(serial = true)]
        trait InstalledPrincipalAgent {
            fn new(name: String) -> Self;
            async fn inspect(&self) -> String;
        }

        struct InstalledPrincipalAgentImpl;

        #[agent_implementation]
        impl InstalledPrincipalAgent for InstalledPrincipalAgentImpl {
            fn new(_name: String) -> Self { Self }

            async fn inspect(&self) -> String {
                assert_eq!(std::env::var("PACKAGE_MARKER").as_deref(), Ok("from-package"));
                assert_eq!(std::env::var("INSTALLER_MARKER").as_deref(), Ok("from-installer"));
                assert_eq!(std::fs::read("/publisher.txt").unwrap(), b"publisher bytes");
                assert_eq!(std::fs::read("/installer.txt").unwrap(), b"installer bytes");
                PrincipalProbeClient::new().whoami().await.unwrap()
            }
        }

        #[tool_definition(version = "1.0.0")]
        trait PrincipalProbe {
            fn whoami(&self, ctx: golem_rust::tool::InvocationContext) -> String;
        }

        struct PrincipalProbeImpl;

        #[tool_implementation]
        impl PrincipalProbe for PrincipalProbeImpl {
            fn whoami(&self, ctx: golem_rust::tool::InvocationContext) -> String {
                let Principal::Agent(agent) = ctx.caller().immediate() else {
                    panic!("the tool was not called by an agent");
                };
                format!("{}:{}", agent.environment_id().uuid, agent.agent_id().uuid)
            }
        }
    "#},
    )?;
    assert!(ctx.cli([cmd::BUILD, flag::YES]).await.success_or_dump());
    assert!(
        ctx.cli(["package", "pack", "--output", "agent.tar"])
            .await
            .success_or_dump()
    );
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        source.replace(
            "  version: 1.0.0\n  calls: [InstalledPrincipalAgent]",
            "  version: 1.0.1\n  calls: [InstalledPrincipalAgent, SupportCall, Escalation]",
        ),
    )?;
    assert!(
        ctx.cli(["package", "pack", "--output", "missing-calls.tar"])
            .await
            .success_or_dump()
    );

    ctx.cd("..");
    fs::create_dir_all(ctx.cwd_path_join("installer"))?;
    ctx.cd("installer");
    fs::write_str(ctx.cwd_path_join("instructions.txt"), "installer bytes")?;
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        format!(
            "{}{}",
            manifest(
                &installer_app.name.0,
                &installer_env.name.0,
                installer.token.secret(),
                "",
            ),
            indoc::indoc! {r#"
            tools:
              principal-probe:
                package: installed-agent
                tool: principal-probe
            agents:
              InstalledPrincipalAgent:
                package: installed-agent
                files:
                  - sourcePath: ./instructions.txt
                    targetPath: /installer.txt
                env:
                  INSTALLER_MARKER: from-installer
                tools: [principal-probe]
        "#},
        ),
    )?;
    assert!(
        ctx.cli(["install", "../agent-publisher/missing-calls.tar"])
            .await
            .success_or_dump()
    );
    assert!(ctx.cli([cmd::BUILD, flag::YES]).await.success_or_dump());
    let rejected = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(!rejected.success());
    let diagnostic = format!("{}\n{}", rejected.stdout_text(), rejected.stderr_text());
    for expected in [
        "Missing agent types required by installed packages",
        "SupportCall",
        "Escalation",
    ] {
        assert!(diagnostic.contains(expected), "{diagnostic}");
    }

    assert!(
        ctx.cli(["install", "../agent-publisher/agent.tar"])
            .await
            .success_or_dump()
    );
    assert!(ctx.cli([cmd::BUILD, flag::YES]).await.success_or_dump());
    assert!(ctx.cli([cmd::DEPLOY, flag::YES]).await.success_or_dump());
    let key = r#"InstalledPrincipalAgent("example")"#;
    let created = ctx
        .cli([
            flag::FORMAT,
            "json",
            cmd::AGENT,
            cmd::CREATE,
            key,
            "--keyed",
        ])
        .await;
    assert!(created.success_or_dump());
    let agent_id = created
        .stdout_json::<Value>()
        .into_iter()
        .find_map(|doc| doc["agentId"].as_str().map(str::to_owned))
        .expect("agent create reports the installed agent ID");
    let invoked = ctx.cli([cmd::AGENT, cmd::INVOKE, key, "inspect"]).await;
    assert!(invoked.success_or_dump());
    let result = invoked.stdout_text();
    assert!(
        result.contains(&format!("{}:{agent_id}", installer_env.id.0)),
        "{result}"
    );
    assert!(
        !result.contains(&publisher_env.id.0.to_string()),
        "{result}"
    );
    Ok(())
}

#[test]
#[timeout("15 minutes")]
async fn installed_agent_static_config_uses_installer_layers() -> anyhow::Result<()> {
    use golem_cli::model::invoke_result_view::InvokeResultView;
    use golem_common::schema::FromSchema;
    use indoc::indoc;
    use serde_json::Value;
    use std::path::Path;

    let mut ctx = TestContext::new();
    ctx.add_env_var("CARGO_BUILD_JOBS", "2");
    assert!(
        ctx.cli(["new", "config-publisher", "--template", "rust", "--yes"])
            .await
            .success_or_dump()
    );
    ctx.cd("config-publisher");
    fs::write_str(
        ctx.cwd_path_join("src/counter_agent.rs"),
        indoc! {r#"
            use golem_rust::agentic::Config;
            use golem_rust::{agent_definition, agent_implementation, ConfigSchema};

            #[derive(ConfigSchema)]
            pub struct Settings {
                pub instructions: String,
                pub greeting: String,
            }

            #[agent_definition(serial = true)]
            pub trait InstalledConfigAgent {
                fn new(name: String, #[agent_config] config: Config<Settings>) -> Self;
                fn read(&self) -> String;
            }

            struct InstalledConfigAgentImpl { config: Config<Settings> }

            #[agent_implementation]
            impl InstalledConfigAgent for InstalledConfigAgentImpl {
                fn new(_name: String, #[agent_config] config: Config<Settings>) -> Self { Self { config } }
                fn read(&self) -> String {
                    let settings = self.config.get().unwrap();
                    format!("{} / {}", settings.instructions, settings.greeting)
                }
            }
        "#},
    )?;
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {}
            app: config-publisher
            package: {{ name: config-agent, version: 1.0.0 }}
            environments:
              local: {{ server: local, componentPresets: debug, tools: {{ defaults: [] }} }}
            components:
              config-publisher:rust-main: {{ dir: ., templates: rust }}
            agents:
              InstalledConfigAgent:
                config:
                  instructions: Package instructions
                  greeting: Package greeting
        "#, versions::sdk::MANIFEST},
    )?;
    assert!(ctx.cli([cmd::BUILD, flag::YES]).await.success_or_dump());
    assert!(
        ctx.cli(["package", "pack", "--output", "config-agent.tar"])
            .await
            .success_or_dump()
    );
    let archive = ctx.cwd_path_join("config-agent.tar");

    ctx.cd("..");
    fs::create_dir_all(ctx.cwd_path_join("config-installer"))?;
    ctx.cd("config-installer");
    std::fs::copy(archive, ctx.cwd_path_join("config-agent.tar"))?;
    let manifest = ctx.cwd_path_join("golem.yaml");
    fs::write_str(
        &manifest,
        formatdoc! {r#"
            manifestVersion: {}
            app: config-installer
            environments:
              local: {{ server: local, tools: {{ defaults: [] }} }}
              preview: {{ server: local, tools: {{ defaults: [] }} }}
            agents:
              InstalledConfigAgent:
                package: config-agent
                config:
                  instructions: Installer instructions
                presets:
                  app-env:preview:
                    config:
                      instructions: Preview instructions
        "#, versions::sdk::MANIFEST},
    )?;
    assert!(
        ctx.cli(["--environment", "local", "install", "./config-agent.tar"])
            .await
            .success_or_dump()
    );
    ctx.start_server().await;

    let original = r#"InstalledConfigAgent("reader")"#;
    let read_config = async |environment: &str, agent: &str| -> anyhow::Result<String> {
        let invoked = ctx
            .cli([
                "--environment",
                environment,
                "--format",
                "json",
                cmd::AGENT,
                cmd::INVOKE,
                agent,
                "read",
                "--no-stream",
            ])
            .await;
        assert!(invoked.success_or_dump(), "{environment}: {agent}");
        let result = invoked.stdout_json::<InvokeResultView>();
        Ok(String::from_value(
            result[0].result_json.as_ref().unwrap().value(),
        )?)
    };

    for (environment, instructions, layer) in [
        ("local", "Installer instructions", "common"),
        ("preview", "Preview instructions", "environment-presets"),
    ] {
        let inspected = ctx
            .cli([
                "--environment",
                environment,
                "--format",
                "json",
                "--show-secrets",
                "config",
                "list",
                "--agent-type",
                "InstalledConfigAgent",
            ])
            .await;
        assert!(inspected.success_or_dump());
        let documents = inspected.stdout_json::<Value>();
        let report = documents
            .iter()
            .find(|doc| doc["$type"] == "config.list")
            .unwrap();
        let fields = report["fields"].as_array().unwrap();
        assert_eq!(fields.len(), 2, "{environment}: {fields:?}");
        let field = |name| {
            fields
                .iter()
                .find(|field| {
                    field["agentType"] == "InstalledConfigAgent"
                        && field["path"] == serde_json::json!([name])
                })
                .unwrap()
        };
        let overridden = field("instructions");
        assert_eq!(overridden["fill"], instructions, "{environment}");
        let origin = &overridden["sources"][0]["origin"];
        assert_eq!(
            origin["layer"],
            format!("agent:InstalledConfigAgent:{layer}"),
            "{environment}"
        );
        assert!(origin["package"].is_null());
        assert!(
            Path::new(origin["file"].as_str().unwrap()).ends_with("config-installer/golem.yaml")
        );
        let instructions_path = if environment == "preview" {
            serde_json::json!([
                "agents",
                "InstalledConfigAgent",
                "presets",
                "app-env:preview",
                "config",
                "instructions"
            ])
        } else {
            serde_json::json!(["agents", "InstalledConfigAgent", "config", "instructions"])
        };
        assert_eq!(origin["path"], instructions_path, "{environment}");

        let untouched = field("greeting");
        assert_eq!(untouched["fill"], "Package greeting", "{environment}");
        let origin = &untouched["sources"][0]["origin"];
        assert_eq!(
            origin["layer"], "agent:InstalledConfigAgent:package",
            "{environment}"
        );
        assert_eq!(origin["package"]["source"], "config-agent.tar");
        assert_eq!(
            origin["path"],
            serde_json::json!(["agents", "InstalledConfigAgent", "config", "greeting"])
        );

        assert!(
            ctx.cli(["--environment", environment, cmd::DEPLOY, flag::YES])
                .await
                .success_or_dump()
        );
        assert_eq!(
            read_config(environment, original).await?,
            format!("{instructions} / Package greeting"),
            "initial deployment in {environment}"
        );
    }

    let installed_manifest = fs::read_to_string(&manifest)?;
    fs::write_str(
        &manifest,
        installed_manifest.replace(
            "instructions: Installer instructions",
            "instructions: Revised installer instructions",
        ),
    )?;
    assert!(
        ctx.cli(["--environment", "local", cmd::DEPLOY, flag::YES])
            .await
            .success_or_dump()
    );
    assert_eq!(
        read_config("local", r#"InstalledConfigAgent("fresh-reader")"#).await?,
        "Revised installer instructions / Package greeting",
        "fresh agent after redeploy"
    );
    assert_eq!(
        read_config("local", original).await?,
        "Installer instructions / Package greeting",
        "original agent after redeploy"
    );
    assert!(
        ctx.cli([
            "--environment",
            "local",
            flag::YES,
            cmd::AGENT,
            "update",
            original,
            "auto",
            "--await",
        ])
        .await
        .success_or_dump(),
        "explicit update of the original agent"
    );
    assert_eq!(
        read_config("local", original).await?,
        "Revised installer instructions / Package greeting",
        "original agent after explicit update"
    );

    for (environment, valid_fill, path) in [
        ("local", "Installer instructions", "config.instructions"),
        (
            "preview",
            "Preview instructions",
            "presets.app-env:preview.config.instructions",
        ),
    ] {
        let valid_entry = format!("instructions: {valid_fill}");
        assert!(installed_manifest.contains(&valid_entry));
        fs::write_str(
            &manifest,
            installed_manifest.replace(&valid_entry, "instructions: [wrong]"),
        )?;
        let expected = format!("agents.InstalledConfigAgent.{path}: invalid supplied config value");
        for command in [
            &[cmd::DEPLOY, flag::YES][..],
            &["config", "list", "--agent-type", "InstalledConfigAgent"][..],
        ] {
            let rejected = ctx
                .cli(
                    ["--environment", environment]
                        .into_iter()
                        .chain(command.iter().copied()),
                )
                .await;
            let output = format!("{}\n{}", rejected.stdout_text(), rejected.stderr_text());
            assert!(!rejected.success(), "{environment} {command:?}: {output}");
            assert!(
                output.contains(&expected),
                "{environment} {command:?}: {output}"
            );
        }
    }
    Ok(())
}

#[test]
#[timeout("15 minutes")]
async fn installed_package_has_no_http_route_until_declared() -> anyhow::Result<()> {
    let mut ctx = TestContext::new();
    ctx.start_server().await;
    assert!(
        ctx.cli([flag::YES, cmd::NEW, "publisher", flag::TEMPLATE, "ts"])
            .await
            .success_or_dump()
    );
    ctx.cd("publisher");
    let http_api = indoc::indoc! {r#"
        httpApi:
          deployments:
            local:
              - domain: localhost:9006
                scheme: http
                agents:
                  CounterAgent: {}
    "#};
    let publisher = formatdoc! {r#"
        manifestVersion: {}
        app: publisher
        package: {{ name: publisher, version: 1.0.0 }}
        environments:
          local:
            server: local
            componentPresets: quick
        components:
          publisher:main:
            templates: ts
        tools:
          bash:
            release: {{ account: builtin-tool-owner@golem.cloud, name: bash, version: "{BASH_VERSION}" }}
            filesystemAccess: allowed
        {http_api}
    "#, versions::sdk::MANIFEST};
    fs::write_str(ctx.cwd_path_join("golem.yaml"), publisher)?;
    assert!(ctx.cli([cmd::BUILD, flag::YES]).await.success_or_dump());
    let pack = ctx.cli(["package", "pack"]).await;
    assert!(pack.success_or_dump());
    assert!(pack.stderr_contains(format!(
        "Omitted HTTP API export: localhost:{}",
        ctx.custom_request_port()
    )));
    let archive = ctx.cwd_path_join("golem-package.tar");

    ctx.cd("..");
    fs::create_dir_all(ctx.cwd_path_join("installer"))?;
    ctx.cd("installer");
    std::fs::copy(archive, ctx.cwd_path_join("publisher.tar"))?;
    let manifest = ctx.cwd_path_join("golem.yaml");
    fs::write_str(
        &manifest,
        formatdoc! {r#"
            manifestVersion: {}
            app: installer
            tools:
              bash:
                release: {{ account: builtin-tool-owner@golem.cloud, name: bash, version: "{BASH_VERSION}" }}
                filesystemAccess: allowed
            environments:
              local:
                server: local
        "#, versions::sdk::MANIFEST},
    )?;
    assert!(
        ctx.cli(["install", "./publisher.tar"])
            .await
            .success_or_dump()
    );
    assert!(ctx.cli([cmd::DEPLOY, flag::YES]).await.success_or_dump());

    let route = format!(
        "http://localhost:{}/counters/probe/value",
        ctx.custom_request_port()
    );
    let client = reqwest::Client::new();
    assert_eq!(client.get(&route).send().await?.status(), 404);

    let installed = fs::read_to_string(&manifest)?;
    fs::write_str(&manifest, format!("{installed}\n{http_api}"))?;
    assert!(ctx.cli([cmd::DEPLOY, flag::YES]).await.success_or_dump());
    let response = client.get(&route).send().await?;
    assert_eq!(response.status(), 200);
    assert_eq!(response.json::<f64>().await?, 0.0);
    Ok(())
}

#[test]
#[timeout("15 minutes")]
async fn installed_tool_deploy_uploads_the_original_package_layer() -> anyhow::Result<()> {
    use golem_client::api::{RegistryServiceClient, RegistryServiceClientLive};
    use golem_client::{Context, Security};
    use golem_common::model::invocation_session_public::PublicTypedValue;
    use golem_common::schema::TypedSchemaValue;
    use golem_schema::render::json_value::to_json_value;
    use serde_json::{Value, json};

    let mut ctx = TestContext::new();
    ctx.start_server().await;
    fs::create_dir_all(ctx.cwd_path_join("package-deploy"))?;
    ctx.cd("package-deploy");
    let component_name = "package-deploy:tool";
    assert!(
        ctx.cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "rust",
            flag::COMPONENT_NAME,
            component_name,
        ])
        .await
        .success_or_dump()
    );
    assert!(
        ctx.cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "rust",
            flag::COMPONENT_NAME,
            "package-deploy:owner",
        ])
        .await
        .success_or_dump()
    );
    let manifest = formatdoc! {r#"
        manifestVersion: {}
        app: package-deploy
        environments:
          local:
            server: local
            componentPresets: debug
            tools:
              defaults: []
    "#, versions::sdk::MANIFEST};
    let manifest_path = ctx.cwd_path_join("golem.yaml");
    let publisher = indoc::indoc! {r#"
        package: { name: package-deploy, version: 1.0.0 }
        tools:
          echo-tool: {}
          alternate-tool: {}
    "#};
    let tool_component = "  package-deploy:tool:\n    dir: tool\n    templates: rust\n";
    fs::write_str(
        &manifest_path,
        format!("{manifest}{publisher}components:\n{tool_component}"),
    )?;
    fs::write_str(
        ctx.cwd_path_join("tool/src/counter_agent.rs"),
        format!(
            "{}\n{}",
            include_str!("../../../../test-components/size-analysis/fixtures/tool/src/lib.rs"),
            indoc::indoc! {r#"
                #[tool_definition(version = "1.0.0")]
                trait AlternateTool {
                    fn echo(&self, value: String) -> String;
                }

                struct AlternateToolImpl;

                #[tool_implementation]
                impl AlternateTool for AlternateToolImpl {
                    fn echo(&self, value: String) -> String {
                        format!("Alternate: {value}")
                    }
                }
            "#},
        ),
    )?;
    for component in ["tool", "owner"] {
        let path = ctx.cwd_path_join(format!("{component}/Cargo.toml"));
        let manifest = fs::read_to_string(&path)?;
        fs::write_str(path, format!("{manifest}\n[workspace]\n"))?;
    }
    assert!(ctx.cli([cmd::BUILD, flag::YES]).await.success_or_dump());
    assert!(ctx.cli(["package", "pack"]).await.success_or_dump());
    let package =
        golem_cli::package::read(std::fs::File::open(ctx.cwd_path_join("golem-package.tar"))?)?;
    let name = golem_common::model::component::ComponentName::try_from(component_name)
        .map_err(anyhow::Error::msg)?;
    let layer_digest = &package.config().components[&name].wasm;
    let layer = package.blob(layer_digest).unwrap();

    let archive = ctx.cwd_path_join("golem-package.tar");
    let (_oci, host) = crate::package::start_registry().await?;
    let reference = format!("{host}/packages/tool:1.0");
    let oci_source = format!("oci://{reference}");
    crate::package::push_package(&reference, &std::fs::read(&archive)?).await?;
    let in_root = "packages/golem-package.tar";
    let first_outside = "../first/golem-package.tar";
    let second_outside = "../second/golem-package.tar";
    for source in [in_root, first_outside, second_outside] {
        let path = ctx.cwd_path_join(source);
        fs::create_dir_all(path.parent().unwrap())?;
        std::fs::copy(&archive, path)?;
    }
    let app_root = platform::app_root(ctx.cwd_path())?;

    let registry = RegistryServiceClientLive {
        context: Context {
            client: reqwest_middleware::ClientBuilder::new(reqwest::Client::new()).build(),
            base_url: ctx.worker_service_url().parse()?,
            security_token: Security::Bearer(golem_client::LOCAL_WELL_KNOWN_TOKEN.to_string()),
        },
    };
    let mut previous_revision = None;
    let mut local_result = None;
    let mut tool_component_id = None;
    // The invocation owner is part of the consuming app, not the package.
    let owner = indoc::indoc! {r#"
        components:
          package-deploy:owner:
            dir: owner
            templates: rust
            tools: [echo-tool]
    "#};
    for (source, expected_provenance, provenance_changed) in [
        (None, None, false),
        (Some(in_root), Some(in_root), true),
        (Some(first_outside), Some("golem-package.tar"), true),
        (Some(second_outside), Some("golem-package.tar"), false),
        (Some(oci_source.as_str()), Some(oci_source.as_str()), true),
    ] {
        if let Some(source) = source {
            fs::write_str(&manifest_path, format!("{manifest}{owner}"))?;
            assert!(ctx.cli(["install", source]).await.success_or_dump());
            let lock: serde_yaml::Value =
                serde_yaml::from_str(&fs::read_to_string(ctx.cwd_path_join("golem.lock"))?)?;
            let locked_source: std::path::PathBuf =
                if let Some(outside) = source.strip_prefix("../") {
                    let mut path = app_root.parent().unwrap().to_path_buf();
                    path.extend(outside.split('/'));
                    path
                } else {
                    source.split('/').collect()
                };
            let pin = &lock["packages"]["package-deploy"];
            if source == oci_source {
                assert_eq!(pin["source"].as_str(), Some(oci_source.as_str()));
                assert_eq!(pin["digest"].as_str(), Some(package.digest()));
                std::fs::remove_dir_all(ctx.config_dir.path().join("package-cache"))?;
            } else {
                assert_eq!(
                    pin["source"].as_str(),
                    Some(fs::path_to_str(&locked_source)?)
                );
            }
            assert!(ctx.cli([cmd::BUILD, flag::YES]).await.success_or_dump());
        } else {
            fs::write_str(
                &manifest_path,
                format!("{manifest}{publisher}{owner}{tool_component}"),
            )?;
        }
        let deploy = ctx.cli(["--format", "json", cmd::DEPLOY, flag::YES]).await;
        assert!(deploy.success_or_dump());
        let documents = deploy.stdout_json::<Value>();
        let plan = documents.iter().find(|doc| doc["$type"] == "deploy.plan");
        if provenance_changed {
            // Compare the entire deployment diff, not only the installed component.
            assert_eq!(
                plan.expect("missing deployment plan")["deploymentDiff"],
                json!({
                    "components": {
                        (component_name): {
                            "wasmChanged": false,
                            "packageMetadataChanged": true,
                            "oplogProcessorConfigChanged": false,
                            "componentConfigChanged": false,
                        }
                    },
                    "publishedToolMiddlewares": {},
                    "universalToolMiddlewaresChanged": false,
                    "toolCompatibilityModeChanged": false,
                    "environmentToolMiddlewareBindings": {},
                    "agentToolMiddlewareBindings": {},
                })
            );
        } else if source.is_some() {
            assert!(plan.is_none(), "Unexpected deployment plan: {plan:#?}");
        }
        let component = ctx
            .cli_with_input(
                ["--format", "json", cmd::COMPONENT, cmd::GET, component_name],
                &[],
            )
            .await;
        assert!(
            component.success(),
            "{}",
            String::from_utf8_lossy(&component.stderr)
        );
        let view: serde_json::Value = serde_json::from_slice(component.stdout())?;
        let id = serde_json::from_value(view["componentId"].clone())?;
        tool_component_id = Some(id);
        let component = registry.get_component(&id).await?;
        let uploaded = registry
            .get_component_wasm(&id, component.revision.into())
            .await?;
        assert_eq!(uploaded.as_ref(), layer);
        let revision = component.revision;
        if let Some(expected_source) = expected_provenance {
            if provenance_changed {
                assert!(revision > previous_revision.unwrap());
            } else {
                assert_eq!(revision, previous_revision.unwrap());
            }
            let origin = serde_json::to_value(component)?;
            assert_eq!(origin["packageMetadata"]["source"], expected_source);
            assert_eq!(origin["packageMetadata"]["packageDigest"], package.digest());
            assert_eq!(
                origin["packageMetadata"]["layerDigest"],
                layer_digest.as_str()
            );
        } else {
            assert!(
                serde_json::to_value(component)?
                    .get("packageMetadata")
                    .is_none()
            );
        }
        previous_revision = Some(revision);

        let invocation = ctx
            .cli_with_input(
                [
                    "--format",
                    "json",
                    cmd::TOOL,
                    cmd::INVOKE,
                    "echo-tool",
                    "echo",
                    "Hello from a tool",
                ],
                &[],
            )
            .await;
        assert!(
            invocation.success(),
            "{}",
            String::from_utf8_lossy(&invocation.stderr)
        );
        let response: serde_json::Value = serde_json::from_slice(invocation.stdout())?;
        let result = &response["result"];
        assert_eq!(result["kind"], "toolsuccess", "{response:#}");
        let typed = TypedSchemaValue::try_from(serde_json::from_value::<PublicTypedValue>(
            result["result"].clone(),
        )?)
        .map_err(anyhow::Error::msg)?;
        let result = to_json_value(typed.graph(), &typed.graph().root, typed.value())?;
        assert_eq!(result, "Hello from a tool");
        if source.is_some() {
            assert_eq!(Some(&result), local_result.as_ref());
        } else {
            local_result = Some(result);
        }
    }

    let installed = fs::read_to_string(&manifest_path)?;
    let lock = std::fs::read(ctx.cwd_path_join("golem.lock"))?;
    let tool_component_id = tool_component_id.unwrap();
    for (selected, excluded, expected) in [
        ("alternate-tool", "echo-tool", "Alternate: selection"),
        ("echo-tool", "alternate-tool", "selection"),
    ] {
        let mut configured: serde_yaml::Value = serde_yaml::from_str(&installed)?;
        configured["tools"] = serde_yaml::from_str(&format!(
            "{selected}: {{ package: package-deploy, tool: {selected} }}"
        ))?;
        configured["components"]["package-deploy:owner"]["tools"] =
            serde_yaml::to_value([selected])?;
        fs::write_str(&manifest_path, serde_yaml::to_string(&configured)?)?;
        assert!(ctx.cli([cmd::BUILD, flag::YES]).await.success_or_dump());
        assert!(ctx.cli([cmd::DEPLOY, flag::YES]).await.success_or_dump());
        let deployed = registry.get_component(&tool_component_id).await?;
        assert_eq!(
            deployed
                .metadata
                .tools
                .keys()
                .map(|name| name.as_str())
                .collect::<Vec<_>>(),
            [selected]
        );
        let invocation = ctx
            .cli_with_input(
                [
                    "--format",
                    "json",
                    cmd::TOOL,
                    cmd::INVOKE,
                    selected,
                    "echo",
                    "selection",
                ],
                &[],
            )
            .await;
        assert!(
            invocation.success(),
            "{}",
            String::from_utf8_lossy(&invocation.stderr)
        );
        let response: Value = serde_json::from_slice(invocation.stdout())?;
        let result = &response["result"];
        assert_eq!(result["kind"], "toolsuccess", "{response:#}");
        let typed = TypedSchemaValue::try_from(serde_json::from_value::<PublicTypedValue>(
            result["result"].clone(),
        )?)
        .map_err(anyhow::Error::msg)?;
        assert_eq!(
            to_json_value(typed.graph(), &typed.graph().root, typed.value())?,
            expected
        );
        let invocation = ctx
            .cli_with_input(
                [
                    "--format",
                    "json",
                    cmd::TOOL,
                    cmd::INVOKE,
                    excluded,
                    "echo",
                    "selection",
                ],
                &[],
            )
            .await;
        assert!(
            !invocation.success(),
            "Unselected tool {excluded} was callable"
        );
        assert_eq!(std::fs::read(ctx.cwd_path_join("golem.lock"))?, lock);
    }

    let mut configured: serde_yaml::Value = serde_yaml::from_str(&installed)?;
    configured["tools"] = serde_yaml::from_str(
        "local-echo: { package: package-deploy, tool: alternate-tool }\nplain-echo: { package: package-deploy, tool: echo-tool }",
    )?;
    configured["components"]["package-deploy:owner"]["tools"] =
        serde_yaml::to_value(["local-echo", "plain-echo"])?;
    fs::write_str(&manifest_path, serde_yaml::to_string(&configured)?)?;
    assert!(ctx.cli([cmd::BUILD, flag::YES]).await.success_or_dump());
    assert!(ctx.cli([cmd::DEPLOY, flag::YES]).await.success_or_dump());
    let deployed = registry.get_component(&tool_component_id).await?;
    assert_eq!(
        deployed
            .metadata
            .tools
            .keys()
            .map(|name| name.as_str())
            .collect::<Vec<_>>(),
        ["local-echo", "plain-echo"]
    );
    let invoke = |tool| {
        ctx.cli_with_input(
            [
                "--format",
                "json",
                cmd::TOOL,
                cmd::INVOKE,
                tool,
                "echo",
                "alias",
            ],
            &[],
        )
    };
    for (name, expected) in [("local-echo", "Alternate: alias"), ("plain-echo", "alias")] {
        let invocation = invoke(name).await;
        assert!(
            invocation.success(),
            "{}",
            String::from_utf8_lossy(&invocation.stderr)
        );
        let response: Value = serde_json::from_slice(invocation.stdout())?;
        let result = &response["result"];
        assert_eq!(result["kind"], "toolsuccess", "{response:#}");
        let typed = TypedSchemaValue::try_from(serde_json::from_value::<PublicTypedValue>(
            result["result"].clone(),
        )?)
        .map_err(anyhow::Error::msg)?;
        assert_eq!(
            to_json_value(typed.graph(), &typed.graph().root, typed.value())?,
            expected
        );
    }
    assert!(!invoke("alternate-tool").await.success());
    assert!(!invoke("echo-tool").await.success());
    assert_eq!(std::fs::read(ctx.cwd_path_join("golem.lock"))?, lock);
    let pack = ctx.cli_with_input(["package", "pack"], &[]).await;
    assert!(
        !pack.success()
            && pack
                .stderr_text()
                .contains("Cannot pack a component with renamed installed tools"),
        "{}",
        pack.stderr_text()
    );

    let development = ctx.cwd_path_join("development");
    fs::create_dir_all(&development)?;
    std::fs::write(development.join("guest.wasm"), layer)?;
    fs::write_str(
        development.join("golem.yaml"),
        format!(
            "{manifest}{publisher}components:\n  {component_name}:\n    componentWasm: guest.wasm\n"
        ),
    )?;
    std::fs::remove_file(ctx.cwd_path_join("golem.lock"))?;
    fs::write_str(
        &manifest_path,
        format!("{manifest}{owner}packages:\n  package-deploy:\n    path: development\n"),
    )?;
    assert!(ctx.cli([cmd::BUILD, flag::YES]).await.success_or_dump());
    assert!(ctx.cli([cmd::DEPLOY, flag::YES]).await.success_or_dump());
    assert!(
        registry
            .get_component(&tool_component_id)
            .await?
            .package_metadata
            .is_none()
    );
    let invocation = ctx
        .cli_with_input(
            [
                "--format",
                "json",
                cmd::TOOL,
                cmd::INVOKE,
                "echo-tool",
                "echo",
                "development package",
            ],
            &[],
        )
        .await;
    assert!(
        invocation.success(),
        "{}",
        String::from_utf8_lossy(&invocation.stderr)
    );
    let response: Value = serde_json::from_slice(invocation.stdout())?;
    let result = &response["result"];
    assert_eq!(result["kind"], "toolsuccess", "{response:#}");
    let typed = TypedSchemaValue::try_from(serde_json::from_value::<PublicTypedValue>(
        result["result"].clone(),
    )?)
    .map_err(anyhow::Error::msg)?;
    assert_eq!(
        to_json_value(typed.graph(), &typed.graph().root, typed.value())?,
        "development package"
    );
    assert!(!ctx.cwd_path_join("golem.lock").exists());
    Ok(())
}

const STAGE_IS_SAME: &str =
    "staging area with current deployment (tool publications excluded): SAME";
const STAGE_IS_DIFFERENT: &str =
    "staging area with current deployment (tool publications excluded): DIFFERENT";

fn output_contains(output: &Output, text: &str) -> bool {
    output.stdout_contains(text) || output.stderr_contains(text)
}

/// Writes the manifest of an application with one component. With `with_api_deployments`, the
/// manifest also has one HTTP API deployment and one MCP deployment of the counter agent.
fn write_manifest(
    ctx: &TestContext,
    version: &str,
    version_check: bool,
    with_api_deployments: bool,
) {
    let api_deployments = if with_api_deployments {
        indoc::indoc! {r#"
            httpApi:
              deployments:
                local:
                  - subdomain: staging-probe
                    agents:
                      CounterAgent: {}
            mcp:
              deployments:
                local:
                  - subdomain: staging-probe-mcp
                    agents:
                      CounterAgent: {}
        "#}
    } else {
        ""
    };
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {manifest_version}
            app: staging-probe
            version: {version}
            environments:
              local:
                server: local
                componentPresets: quick
                deployment:
                  versionCheck: {version_check}
            components:
              staging-probe:main:
                templates: ts
            tools:
              bash:
                release: {{ account: builtin-tool-owner@golem.cloud, name: bash, version: "{BASH_VERSION}" }}
                filesystemAccess: allowed
            {api_deployments}
        "#, manifest_version = versions::sdk::MANIFEST},
    )
    .unwrap();
}

/// Creates the application and deploys it with its HTTP API deployment and MCP deployment.
async fn deploy_app_with_api_deployments(ctx: &mut TestContext, version_check: bool) {
    assert!(
        ctx.cli([flag::YES, cmd::NEW, "staging-probe", flag::TEMPLATE, "ts"])
            .await
            .success_or_dump()
    );
    ctx.cd("staging-probe");
    write_manifest(ctx, "v1.0.0", version_check, true);
    assert!(ctx.cli([cmd::DEPLOY, flag::YES]).await.success_or_dump());
}

#[test]
#[timeout("10 minutes")]
async fn deploy_upload_sizes_follow_staging_without_reconciling_noops() {
    use serde_json::{Value, json};

    let mut ctx = TestContext::new();
    ctx.start_server().await;
    deploy_app_with_api_deployments(&mut ctx, false).await;
    fs::write_str(ctx.cwd_path_join("payload.txt"), "nineteen-byte-file\n").unwrap();
    let manifest = ctx.cwd_path_join("golem.yaml");
    let original = std::fs::read_to_string(&manifest).unwrap();
    let with_payload = format!(
        "{original}\nagents:\n  CounterAgent:\n    files:\n      - sourcePath: payload.txt\n        targetPath: /payload.txt\n"
    );
    fs::write_str(&manifest, &with_payload).unwrap();

    let plan = ctx.cli([cmd::DEPLOY, "--plan", flag::FORMAT, "json"]).await;
    assert!(plan.success_or_dump());
    let documents = plan.stdout_json::<Value>();
    let sizes = &documents
        .iter()
        .find(|document| document["$type"] == "deploy.plan")
        .unwrap()["uploadSizes"];
    assert_eq!(
        sizes,
        &json!({"components": {"staging-probe:main": {
        "wasmBytes": 0, "fileBytes": 19
    }}, "totalBytes": 19})
    );

    assert!(
        ctx.cli([cmd::DEPLOY, "--stage", flag::YES])
            .await
            .success_or_dump()
    );
    let plan = ctx.cli([cmd::DEPLOY, "--plan", flag::FORMAT, "json"]).await;
    assert!(plan.success_or_dump());
    let documents = plan.stdout_json::<Value>();
    let sizes = &documents
        .iter()
        .find(|document| document["$type"] == "deploy.plan")
        .unwrap()["uploadSizes"];
    assert_eq!(sizes, &json!({"components": {}, "totalBytes": 0}));

    fs::write_str(ctx.cwd_path_join("payload.txt"), "twenty-three-byte-file\n").unwrap();
    let plan = ctx.cli([cmd::DEPLOY, "--plan", flag::FORMAT, "json"]).await;
    assert!(plan.success_or_dump());
    let documents = plan.stdout_json::<Value>();
    let sizes = &documents
        .iter()
        .find(|document| document["$type"] == "deploy.plan")
        .unwrap()["uploadSizes"];
    assert_eq!(
        sizes,
        &json!({"components": {"staging-probe:main": {
        "wasmBytes": 0, "fileBytes": 23
    }}, "totalBytes": 23})
    );

    fs::write_str(&manifest, original).unwrap();
    let plan = ctx.cli([cmd::DEPLOY, "--plan", flag::FORMAT, "json"]).await;
    assert!(plan.success_or_dump());
    assert!(
        plan.stdout_json::<Value>()
            .iter()
            .all(|document| document["$type"] != "deploy.plan")
    );

    fs::write_str(
        &manifest,
        formatdoc! {"
            {with_payload}
            retryPolicyDefaults:
              local:
                default-retry:
                  priority: 10
                  predicate: true
                  policy: never
        "},
    )
    .unwrap();
    assert!(ctx.cli([cmd::DEPLOY, flag::YES]).await.success_or_dump());
    fs::write_str(ctx.cwd_path_join("payload.txt"), "nineteen-byte-file\n").unwrap();
    assert!(
        ctx.cli([cmd::DEPLOY, "--stage", flag::YES])
            .await
            .success_or_dump()
    );
    fs::write_str(ctx.cwd_path_join("payload.txt"), "twenty-three-byte-file\n").unwrap();

    let plan = ctx.cli([cmd::DEPLOY, "--plan", flag::FORMAT, "json"]).await;
    assert!(plan.success_or_dump());
    assert!(output_contains(&plan, STAGE_IS_DIFFERENT));
    let documents = plan.stdout_json::<Value>();
    let plan = documents
        .iter()
        .find(|document| document["$type"] == "deploy.plan")
        .unwrap();
    assert_eq!(
        plan["environmentSetup"]["skippedAlreadyExists"]["retryPolicies"],
        json!(["default-retry"])
    );
    assert_eq!(
        plan["uploadSizes"],
        json!({"components": {}, "totalBytes": 0})
    );
    let deploy = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(deploy.success_or_dump());
    assert!(!output_contains(
        &deploy,
        "Applying changes to the staging area"
    ));
}

#[test]
#[timeout("10 minutes")]
async fn deploy_rejects_an_existing_version_before_it_changes_the_staging_area() {
    let mut ctx = TestContext::new();
    ctx.start_server().await;
    deploy_app_with_api_deployments(&mut ctx, true).await;

    write_manifest(&ctx, "v1.0.0", true, false);

    let plan = ctx.cli([cmd::DEPLOY, "--plan"]).await;
    assert!(!plan.success(), "plan must report the version conflict");
    assert!(output_contains(
        &plan,
        "Deployment version v1.0.0 already exists in the environment"
    ));

    let deploy = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(!deploy.success(), "deploy must reject the version conflict");
    assert!(output_contains(
        &deploy,
        "Deployment version v1.0.0 already exists in the environment"
    ));
    assert!(!output_contains(&deploy, "changes to the staging area"));

    write_manifest(&ctx, "v1.0.1", true, false);

    let plan = ctx.cli([cmd::DEPLOY, "--plan"]).await;
    assert!(plan.success_or_dump());
    assert!(output_contains(&plan, STAGE_IS_SAME));

    assert!(ctx.cli([cmd::DEPLOY, flag::YES]).await.success_or_dump());
}

#[test]
#[timeout("10 minutes")]
async fn plan_reports_the_version_resolved_from_a_git_tag() {
    let mut ctx = TestContext::new();
    ctx.start_server().await;
    deploy_app_with_api_deployments(&mut ctx, false).await;
    // Without the API deployments, the plan has deployment changes, so it reports the version.
    write_manifest(&ctx, r#"{ git: { tagPattern: "v*" } }"#, false, false);

    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(["-c", "user.email=test@example.com", "-c", "user.name=Test"])
            .args(args)
            .current_dir(ctx.cwd_path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "commit"]);
    git(&["tag", "v2.0.0"]);

    let plan = ctx.cli([cmd::DEPLOY, "--plan", flag::FORMAT, "json"]).await;
    assert!(plan.success_or_dump());
    let plan = plan
        .stdout_json::<DeployPlanView>()
        .into_iter()
        .find(|document| document.kind == "deploy.plan")
        .unwrap();
    assert_eq!(plan.deployment_version.as_deref(), Some("v2.0.0"));
}

#[test]
#[timeout("10 minutes")]
async fn stage_accepts_an_existing_version() {
    let mut ctx = TestContext::new();
    ctx.start_server().await;
    deploy_app_with_api_deployments(&mut ctx, true).await;

    write_manifest(&ctx, "v1.0.0", true, false);
    assert!(
        ctx.cli([cmd::DEPLOY, "--stage", flag::YES])
            .await
            .success_or_dump()
    );

    let plan = ctx.cli([cmd::DEPLOY, "--plan"]).await;
    assert!(!plan.success(), "plan must report the version conflict");
    assert!(output_contains(&plan, STAGE_IS_DIFFERENT));
    assert!(output_contains(
        &plan,
        "Deployment version v1.0.0 already exists in the environment"
    ));
}

#[test]
#[timeout("10 minutes")]
async fn deploy_succeeds_when_the_staging_area_deleted_entities_of_the_current_deployment() {
    let mut ctx = TestContext::new();
    ctx.start_server().await;
    deploy_app_with_api_deployments(&mut ctx, false).await;

    write_manifest(&ctx, "v1.0.1", false, false);
    assert!(
        ctx.cli([cmd::DEPLOY, "--stage", flag::YES])
            .await
            .success_or_dump()
    );

    let plan = ctx.cli([cmd::DEPLOY, "--plan"]).await;
    assert!(plan.success_or_dump());
    assert!(output_contains(&plan, STAGE_IS_DIFFERENT));
    assert!(output_contains(&plan, "delete HTTP API deployment"));
    assert!(output_contains(&plan, "delete MCP deployment"));

    assert!(ctx.cli([cmd::DEPLOY, flag::YES]).await.success_or_dump());

    let plan = ctx.cli([cmd::DEPLOY, "--plan"]).await;
    assert!(plan.success_or_dump());
    assert!(output_contains(
        &plan,
        "no changes are required for the environment"
    ));
}

#[test]
#[timeout("10 minutes")]
async fn rollback_restores_entities_that_the_staging_area_deleted() {
    let mut ctx = TestContext::new();
    ctx.start_server().await;
    deploy_app_with_api_deployments(&mut ctx, false).await;

    write_manifest(&ctx, "v1.0.1", false, false);
    assert!(ctx.cli([cmd::DEPLOY, flag::YES]).await.success_or_dump());

    assert!(
        ctx.cli([cmd::DEPLOY, "--version", "v1.0.0", flag::YES])
            .await
            .success_or_dump()
    );

    let plan = ctx.cli([cmd::DEPLOY, "--plan"]).await;
    assert!(plan.success_or_dump());
    assert!(output_contains(&plan, STAGE_IS_DIFFERENT));
    assert!(output_contains(&plan, "delete HTTP API deployment"));
    assert!(output_contains(&plan, "delete MCP deployment"));

    assert!(ctx.cli([cmd::DEPLOY, flag::YES]).await.success_or_dump());
}
