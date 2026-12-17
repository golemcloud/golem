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

use crate::app::{Output, TestContext, cmd, flag};
use crate::{Tracing, workspace_path};
use golem_cli::fs;
use golem_cli::versions::sdk::MANIFEST as MANIFEST_VERSION;
use golem_client::api::{RegistryServiceClient, RegistryServiceClientLive};
use golem_client::model::{DeploymentCreation, TokenCreation};
use golem_client::{Context, Security};
use golem_common::model::account::{AccountCreation, AccountEmail, AccountId};
use golem_common::model::application::{Application, ApplicationCreation, ApplicationName};
use golem_common::model::auth::TokenSecret;
use golem_common::model::component::{
    ComponentCreation, ComponentName, ComponentUpdate, ToolDeploymentConfigCreation,
    ToolProvisionConfigCreation,
};
use golem_common::model::deployment::DeploymentVersion;
use golem_common::model::diff::Hashable;
use golem_common::model::environment::{Environment, EnvironmentCreation, EnvironmentName};
use golem_common::model::environment_tool_grant::{
    EnvironmentToolGrantCreation, EnvironmentToolGrantDeletion,
};
use golem_common::model::environment_tool_middleware_grant::EnvironmentToolMiddlewareGrantDeletion;
use golem_common::model::json::NormalizedJsonValue;
use golem_common::model::tool::{RemoteToolDeployment, ToolName};
use golem_common::model::tool_middleware::ToolMiddlewareName;
use golem_common::model::tool_release::{ToolRelease, ToolReleaseById, ToolReleaseReference};
use golem_common::schema::SchemaGraph;
use golem_common::schema::tool::{
    CommandBody, CommandNode, CommandTree, Doc, Globals, Positionals, Tool, ToolMiddleware,
    ToolMiddlewareScope,
};
use jiff::Timestamp;
use reqwest_middleware::ClientBuilder;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use test_r::{inherit_test_dep, test, timeout};
use tokio::fs::File;
use url::Url;
use uuid::Uuid;

inherit_test_dep!(Tracing);

pub(super) struct RegistryUser {
    account_id: AccountId,
    pub(super) account_email: AccountEmail,
    pub(super) token: TokenSecret,
    client: RegistryServiceClientLive,
}

pub(super) fn registry_client(base_url: &Url, token: &str) -> RegistryServiceClientLive {
    RegistryServiceClientLive {
        context: Context {
            client: ClientBuilder::new(reqwest::Client::new()).build(),
            base_url: base_url.clone(),
            security_token: Security::Bearer(token.to_string()),
        },
    }
}

pub(super) async fn create_registry_user(
    admin: &RegistryServiceClientLive,
    base_url: &Url,
    label: &str,
) -> anyhow::Result<RegistryUser> {
    let name = format!("{label}-{}", Uuid::new_v4());
    let account = admin
        .create_account(&AccountCreation {
            name: name.clone(),
            email: AccountEmail::new(format!("{name}@golem.cloud")),
            roles: Vec::new(),
        })
        .await?;
    let token = admin
        .create_token(
            &account.id.0,
            &TokenCreation {
                expires_at: Timestamp::MAX,
            },
        )
        .await?
        .secret;
    let client = registry_client(base_url, token.secret());

    Ok(RegistryUser {
        account_id: account.id,
        account_email: account.email,
        token,
        client,
    })
}

pub(super) async fn create_app_and_environment(
    user: &RegistryUser,
    label: &str,
) -> anyhow::Result<(Application, Environment)> {
    let application = user
        .client
        .create_application(
            &user.account_id.0,
            &ApplicationCreation {
                name: ApplicationName(format!("{label}-app-{}", Uuid::new_v4())),
            },
        )
        .await?;
    let environment = user
        .client
        .create_environment(
            &application.id.0,
            &EnvironmentCreation {
                name: EnvironmentName(format!("{label}-env-{}", Uuid::new_v4())),
                compatibility_check: false,
                tool_compatibility_mode: Default::default(),
                version_check: false,
                security_overrides: false,
            },
        )
        .await?;
    Ok((application, environment))
}

fn remote_release_tool(version: &str) -> Tool {
    Tool {
        version: version.to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree {
            nodes: vec![CommandNode {
                name: "search".to_string(),
                aliases: Vec::new(),
                doc: Doc::default(),
                http: None,
                globals: Globals::default(),
                subcommands: Vec::new(),
                body: Some(CommandBody {
                    positionals: Positionals::default(),
                    options: Vec::new(),
                    flags: Vec::new(),
                    constraints: Vec::new(),
                    stdin: None,
                    stdout: None,
                    stderr: None,
                    result: None,
                    errors: Vec::new(),
                    annotations: None,
                }),
            }],
        },
        schema: SchemaGraph::empty(),
    }
}

fn publisher_tool_config() -> ToolDeploymentConfigCreation {
    ToolDeploymentConfigCreation {
        provision: ToolProvisionConfigCreation {
            config: NormalizedJsonValue::new(serde_json::json!({})),
            env: BTreeMap::new(),
            plugin_installations: Vec::new(),
            files: BTreeMap::new(),
        },
        environment_binding: None,
        component_bindings: BTreeMap::new(),
        agent_bindings: BTreeMap::new(),
    }
}

fn remote_release_middleware(version: &str) -> ToolMiddleware {
    ToolMiddleware {
        name: "audit".to_string(),
        version: version.to_string(),
        aliases: Vec::new(),
        doc: Doc::default(),
        parameter_schema: SchemaGraph::empty(),
        scope: ToolMiddlewareScope::Universal,
    }
}

fn wasm_files_under(root: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut wasm_files = Vec::new();
    let mut directories = vec![root.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory)? {
            let path = entry?.path();
            if path.is_dir() {
                directories.push(path);
            } else if path.extension() == Some(OsStr::new("wasm")) {
                wasm_files.push(path);
            }
        }
    }
    Ok(wasm_files)
}

struct RemoteReleaseBridgeProject {
    ctx: TestContext,
    consumer: RegistryUser,
    application: Application,
    environment: Environment,
    release: ToolRelease,
    manifest: String,
}

async fn remote_release_bridge_project() -> anyhow::Result<RemoteReleaseBridgeProject> {
    let mut ctx = TestContext::new();
    ctx.enable_native_conformance_tool();
    ctx.start_server().await;

    let base_url = Url::parse(&format!("http://localhost:{}", ctx.router_port()))?;
    let admin = registry_client(&base_url, golem_client::LOCAL_WELL_KNOWN_TOKEN);
    let publisher = create_registry_user(&admin, &base_url, "tool-publisher").await?;
    let consumer = create_registry_user(&admin, &base_url, "tool-consumer").await?;
    let (_, publisher_environment) =
        create_app_and_environment(&publisher, "tool-publisher").await?;
    let (consumer_application, consumer_environment) =
        create_app_and_environment(&consumer, "tool-consumer").await?;
    let tool_name = ToolName::try_from("search").unwrap();

    let component_wasm =
        workspace_path().join("sdks/ts/packages/golem-ts-sdk/wasm/agent_guest.wasm");
    publisher
        .client
        .create_component(
            &publisher_environment.id.0,
            &ComponentCreation {
                package_metadata: None,
                component_provision_config: Default::default(),
                component_name: ComponentName::try_from("publisher-tools:search")
                    .map_err(anyhow::Error::msg)?,
                agent_types: Vec::new(),
                oplog_processor_config: None,
                agent_type_provision_configs: BTreeMap::new(),
                tools: vec![remote_release_tool("1.2.0")],
                tool_deployment_configs: BTreeMap::from([(
                    tool_name.clone(),
                    publisher_tool_config(),
                )]),
                tool_middlewares: vec![remote_release_middleware("1.2.0")],
                tool_middleware_provision_configs: BTreeMap::from([(
                    ToolMiddlewareName::try_from("audit").unwrap(),
                    publisher_tool_config().provision,
                )]),
            },
            File::open(&component_wasm).await?,
            None::<File>,
        )
        .await?;

    let publisher_plan = publisher
        .client
        .get_environment_deployment_plan(&publisher_environment.id.0)
        .await?;
    let mut publisher_hash_input = publisher_plan.to_diffable();
    for ambient in &publisher_plan.ambient_tools {
        publisher_hash_input.remote_tools.insert(
            ambient.name.to_string(),
            ambient
                .to_diffable(std::iter::empty(), &BTreeMap::new(), &BTreeMap::new())
                .into(),
        );
    }
    publisher_hash_input
        .published_tools
        .insert(tool_name.to_string());
    publisher_hash_input
        .published_tool_middlewares
        .insert("audit".into());
    publisher
        .client
        .deploy_environment(
            &publisher_environment.id.0,
            &DeploymentCreation {
                current_revision: publisher_plan.current_revision,
                expected_deployment_hash: publisher_hash_input.hash()?,
                version: DeploymentVersion("publisher-1.2.0".to_string()),
                agent_secret_defaults: Vec::new(),
                quota_resource_defaults: Vec::new(),
                retry_policy_defaults: Vec::new(),
                publish_tools: vec![tool_name.clone()],
                remote_tools: publisher_plan
                    .ambient_tools
                    .iter()
                    .map(|ambient| RemoteToolDeployment {
                        name: ambient.name.clone(),
                        release: ToolReleaseReference::ById(ToolReleaseById {
                            release_id: ambient.release_id,
                        }),
                        provision: ambient.provision.clone(),
                        environment_binding: Some(ambient.environment_binding.clone()),
                        component_bindings: BTreeMap::new(),
                        agent_bindings: BTreeMap::new(),
                    })
                    .collect(),
                mcp_imports: Vec::new(),
                publish_tool_middlewares: vec![ToolMiddlewareName::try_from("audit").unwrap()],
                remote_tool_middlewares: Vec::new(),
                universal_tool_middlewares: Vec::new(),
                environment_tool_middleware_bindings: BTreeMap::new(),
                agent_tool_middleware_bindings: BTreeMap::new(),
                replace_incompatible_agent_secrets: false,
            },
        )
        .await?;

    let release = publisher
        .client
        .list_account_tool_releases(&publisher.account_id.0)
        .await?
        .values
        .into_iter()
        .find(|release| release.name == tool_name && release.version == "1.2.0")
        .expect("publisher deployment must create search@1.2.0");

    let yaml_string = |value: &str| serde_json::to_string(value).unwrap();
    let consumer_manifest = format!(
        r#"manifestVersion: {MANIFEST_VERSION}
app: {application}

tools:
  search:
    release:
      account: {publisher_account}
      name: search
      version: "1.2.0"
  middleware:
    audit:
      release:
        account: {publisher_account}
        name: audit
        version: "1.2.0"

environments:
  {environment}:
    server:
      url: {server_url}
      workerUrl: {server_url}
      allowInsecure: true
      auth:
        staticToken: {token}
    tools:
      search:
        middleware: [audit]

bridge:
  rust:
    internal:
      outputDir: generated
      tools: [search]
"#,
        application = yaml_string(&consumer_application.name.0),
        environment = yaml_string(&consumer_environment.name.0),
        server_url = yaml_string(base_url.as_str()),
        token = yaml_string(consumer.token.secret()),
        publisher_account = yaml_string(publisher.account_email.as_str()),
    );
    fs::write_str(ctx.cwd_path_join("golem.yaml"), &consumer_manifest)?;

    Ok(RemoteReleaseBridgeProject {
        ctx,
        consumer,
        application: consumer_application,
        environment: consumer_environment,
        release,
        manifest: consumer_manifest,
    })
}

#[test]
#[timeout("2m")]
async fn remote_release_bridge_automatically_reconciles_its_environment_grant(
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let RemoteReleaseBridgeProject {
        ctx,
        consumer,
        application: consumer_application,
        environment: consumer_environment,
        release,
        manifest: consumer_manifest,
    } = remote_release_bridge_project().await?;
    let base_url = Url::parse(&format!("http://localhost:{}", ctx.router_port()))?;
    let yaml_string = |value: &str| serde_json::to_string(value).unwrap();

    let checked_build = ctx.cli([cmd::BUILD, flag::STEP, "check"]).await;
    assert!(checked_build.success_or_dump());
    for expected in [
        "preparation Tool",
        "ToolRelease",
        "MiddlewareRelease",
        "RemoteRead",
        "ConditionalGrantUpsert",
        "preparation bridge tool selectors",
    ] {
        assert!(
            checked_build.stdout_contains(expected) || checked_build.stderr_contains(expected),
            "{expected}"
        );
    }
    assert!(
        consumer
            .client
            .list_environment_tool_grants(&consumer_environment.id.0)
            .await?
            .values
            .is_empty()
    );
    assert!(
        consumer
            .client
            .list_environment_tool_middleware_grants(&consumer_environment.id.0)
            .await?
            .values
            .is_empty()
    );

    let staged_deployment = ctx.cli([cmd::DEPLOY, "--stage"]).await;
    assert!(!staged_deployment.success());
    assert!(
        staged_deployment
            .stdout_contains("requires environment tool or tool middleware grant changes")
            || staged_deployment
                .stderr_contains("requires environment tool or tool middleware grant changes")
    );
    assert!(
        consumer
            .client
            .list_environment_tool_grants(&consumer_environment.id.0)
            .await?
            .values
            .is_empty(),
        "staging must not create an environment grant"
    );

    let deployment_plan = ctx.cli([cmd::DEPLOY, "--plan"]).await;
    assert!(deployment_plan.success_or_dump());
    assert!(
        deployment_plan.stdout_contains("environment tool grant reconciliation")
            || deployment_plan.stderr_contains("environment tool grant reconciliation")
    );
    assert!(
        deployment_plan.stdout_contains("Planning stopped")
            || deployment_plan.stderr_contains("Planning stopped")
    );
    assert!(
        deployment_plan.stdout_contains("--plan does not apply them")
            || deployment_plan.stderr_contains("--plan does not apply them")
    );
    assert!(
        consumer
            .client
            .list_environment_tool_grants(&consumer_environment.id.0)
            .await?
            .values
            .is_empty(),
        "planning must not create the automatic grant"
    );

    let mut oversized: serde_json::Value = serde_yaml::from_str(&consumer_manifest)?;
    for index in 0..=golem_cli::app::build::plan::BuildPlanLimits::default().edges {
        oversized["environments"][consumer_environment.name.0.as_str()]["tools"]
            [format!("unused-{index}")] = serde_json::json!({"middleware": ["audit"]});
    }
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        serde_yaml::to_string(&oversized)?,
    )?;
    let refused = ctx
        .cli([flag::YES, cmd::BUILD, flag::STEP, "gen-bridge"])
        .await;
    assert!(!refused.success());
    assert!(
        refused.stdout_contains("Build plan edge limit exceeded")
            || refused.stderr_contains("Build plan edge limit exceeded")
    );
    assert!(
        consumer
            .client
            .list_environment_tool_grants(&consumer_environment.id.0)
            .await?
            .values
            .is_empty()
            && consumer
                .client
                .list_environment_tool_middleware_grants(&consumer_environment.id.0)
                .await?
                .values
                .is_empty(),
        "oversized preparation must fail before either kind of grant write"
    );

    for invalid in [
        consumer_manifest.replace(
            "tools: [search]",
            "tools: [search, missing-environment-tool]",
        ),
        consumer_manifest.replace(
            "name: audit\n        version: \"1.2.0\"",
            "name: audit\n        version: \"99.0.0\"",
        ),
    ] {
        fs::write_str(ctx.cwd_path_join("golem.yaml"), invalid)?;
        let refused = ctx
            .cli([flag::YES, cmd::BUILD, flag::STEP, "gen-bridge"])
            .await;
        assert!(!refused.success());
        assert!(refused.stdout_contains("preparation Tool"));
        assert!(
            consumer
                .client
                .list_environment_tool_grants(&consumer_environment.id.0)
                .await?
                .values
                .is_empty(),
            "invalid preparation must fail before tool grant writes"
        );
        assert!(
            consumer
                .client
                .list_environment_tool_middleware_grants(&consumer_environment.id.0)
                .await?
                .values
                .is_empty(),
            "invalid preparation must fail before middleware grant writes"
        );
    }
    fs::write_str(ctx.cwd_path_join("golem.yaml"), &consumer_manifest)?;
    let granted_build = ctx
        .cli([flag::YES, cmd::BUILD, flag::STEP, "gen-bridge"])
        .await;
    assert!(granted_build.success_or_dump());
    assert!(
        granted_build.stdout_contains("environment tool grants required by the checked build")
            || granted_build
                .stderr_contains("environment tool grants required by the checked build")
    );
    assert!(
        granted_build
            .stdout_contains_ordered(["preparation Tool", "Applying environment tool grant setup"])
    );
    assert!(
        granted_build.stdout_contains("Committed environment tool grant setup")
            || granted_build.stderr_contains("Committed environment tool grant setup")
    );
    let grants = consumer
        .client
        .list_environment_tool_grants(&consumer_environment.id.0)
        .await?
        .values;
    assert_eq!(grants.len(), 1);
    let grant = &grants[0];
    assert!(grant.grant.automatic);
    assert_eq!(grant.release.id, release.id);
    let middleware_grants = consumer
        .client
        .list_environment_tool_middleware_grants(&consumer_environment.id.0)
        .await?
        .values;
    assert_eq!(middleware_grants.len(), 1);
    assert!(middleware_grants[0].grant.automatic);
    assert_eq!(middleware_grants[0].release.name.as_str(), "audit");
    assert!(
        ctx.cwd_path_join("generated/search-tool-guest-client/Cargo.toml")
            .is_file()
    );
    assert!(
        wasm_files_under(ctx.cwd_path())?.is_empty(),
        "remote-release bridge generation must not fetch or require publisher WASM"
    );

    let marker_dir = ctx.cwd_path_join("golem-temp/task-results");
    let mut remote_release_bridge_marker = None;
    for entry in std::fs::read_dir(&marker_dir)? {
        let marker: serde_json::Value = serde_json::from_slice(&std::fs::read(entry?.path())?)?;
        if marker.get("kind").and_then(serde_json::Value::as_str)
            == Some("GenerateBridgeSdkMarkerHash")
        {
            remote_release_bridge_marker = Some(marker);
            break;
        }
    }
    let marker_input = remote_release_bridge_marker
        .expect("remote-release bridge generation must write a cache marker")
        .get("hashInput")
        .and_then(serde_json::Value::as_str)
        .expect("remote-release bridge cache marker must retain its hash input")
        .to_string();
    for expected in [
        release.id.to_string(),
        release.metadata_version,
        release.metadata_digest.to_string(),
        grant.release.source_digest.to_string(),
    ] {
        assert!(
            marker_input.contains(&expected),
            "remote-release bridge cache identity must include {expected}: {marker_input}"
        );
    }

    consumer
        .client
        .delete_environment_tool_grant(
            &grant.grant.id.0,
            &EnvironmentToolGrantDeletion { automatic: true },
        )
        .await?;
    let deployment = ctx.cli([flag::YES, cmd::DEPLOY]).await;
    assert!(deployment.success_or_dump());
    assert!(deployment.stdout_contains_ordered([
        "Planning environment tool grant reconciliation",
        "Applying environment tool grant setup as a separate committed step",
        "Committed environment tool grant setup",
        "Preparing deployment",
        "Deploying staged changes to the environment",
    ]));

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        format!(
            r#"manifestVersion: {MANIFEST_VERSION}
app: {application}

environments:
  {environment}:
    server:
      url: {server_url}
      workerUrl: {server_url}
      allowInsecure: true
      auth:
        staticToken: {token}
"#,
            application = yaml_string(&consumer_application.name.0),
            environment = yaml_string(&consumer_environment.name.0),
            server_url = yaml_string(base_url.as_str()),
            token = yaml_string(consumer.token.secret()),
        ),
    )?;
    let deletion_only_plan = ctx.cli([cmd::DEPLOY, "--plan"]).await;
    assert!(deletion_only_plan.success_or_dump());
    assert!(deletion_only_plan.stdout_contains_ordered([
        "Planning environment tool grant reconciliation",
        "Preparing deployment",
    ]));
    assert!(
        !deletion_only_plan.stdout_contains("Planning stopped")
            && !deletion_only_plan.stderr_contains("Planning stopped"),
        "grant cleanup must not prevent the remaining deployment plan"
    );
    let stale_grants = consumer
        .client
        .list_environment_tool_grants(&consumer_environment.id.0)
        .await?
        .values
        .into_iter()
        .filter(|grant| grant.release.id == release.id)
        .collect::<Vec<_>>();
    assert_eq!(
        stale_grants.len(),
        1,
        "planning must not delete stale grants"
    );
    assert!(stale_grants[0].grant.automatic);
    fs::write_str(ctx.cwd_path_join("golem.yaml"), &consumer_manifest)?;

    let administrator_managed = consumer
        .client
        .create_environment_tool_grant(
            &consumer_environment.id.0,
            &EnvironmentToolGrantCreation {
                release: ToolReleaseReference::ById(ToolReleaseById {
                    release_id: release.id,
                }),
                automatic: false,
            },
        )
        .await?;
    assert!(!administrator_managed.grant.automatic);
    assert!(
        consumer
            .client
            .delete_environment_tool_grant(
                &administrator_managed.grant.id.0,
                &EnvironmentToolGrantDeletion { automatic: true },
            )
            .await
            .is_err(),
        "automatic reconciliation must not delete an administrator-managed grant"
    );
    let still_administrator_managed = consumer
        .client
        .create_environment_tool_grant(
            &consumer_environment.id.0,
            &EnvironmentToolGrantCreation {
                release: ToolReleaseReference::ById(ToolReleaseById {
                    release_id: release.id,
                }),
                automatic: true,
            },
        )
        .await?;
    assert_eq!(
        still_administrator_managed.grant.id,
        administrator_managed.grant.id
    );
    assert!(
        !still_administrator_managed.grant.automatic,
        "automatic reconciliation must not adopt an active administrator-managed grant"
    );

    assert!(
        consumer
            .client
            .delete_environment_tool_grant(
                &still_administrator_managed.grant.id.0,
                &EnvironmentToolGrantDeletion { automatic: true },
            )
            .await
            .is_err(),
        "automatic reconciliation must still be unable to delete the pinned administrator-managed grant"
    );
    consumer
        .client
        .delete_environment_tool_grant(
            &administrator_managed.grant.id.0,
            &EnvironmentToolGrantDeletion { automatic: false },
        )
        .await?;
    let restored_automatic = consumer
        .client
        .create_environment_tool_grant(
            &consumer_environment.id.0,
            &EnvironmentToolGrantCreation {
                release: ToolReleaseReference::ById(ToolReleaseById {
                    release_id: release.id,
                }),
                automatic: true,
            },
        )
        .await?;
    assert!(
        restored_automatic.grant.automatic,
        "automatic reconciliation must be able to restore an administrator-deleted grant as automatic"
    );
    consumer
        .client
        .delete_environment_tool_grant(
            &restored_automatic.grant.id.0,
            &EnvironmentToolGrantDeletion { automatic: true },
        )
        .await?;

    Ok(())
}

#[test]
#[timeout("5m")]
async fn late_middleware_metadata_prepares_native_and_mcp_bridges(
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let RemoteReleaseBridgeProject {
        ctx,
        environment,
        manifest,
        ..
    } = remote_release_bridge_project().await?;
    let seeds = tempfile::tempdir()?;
    let fixture = workspace_path().join("cli/golem-cli/test-data/build-plan/middleware-bootstrap");
    std::fs::create_dir(seeds.path().join("src"))?;
    std::fs::copy(fixture.join("src/lib.rs"), seeds.path().join("src/lib.rs"))?;
    fs::write_str(
        seeds.path().join("Cargo.toml"),
        fs::read_to_string(fixture.join("Cargo.toml"))?.replace(
            "__GOLEM_RUST_PATH__",
            workspace_path()
                .join("sdks/rust/golem-rust")
                .to_str()
                .unwrap(),
        ),
    )?;
    for (name, feature) in [("owner", "provider"), ("late", "x")] {
        let output = tokio::process::Command::new("cargo")
            .current_dir(seeds.path())
            .args(["build", "--target", "wasm32-wasip2", "--features", feature])
            .env("CARGO_INCREMENTAL", "0")
            .env("CARGO_TARGET_DIR", seeds.path().join("target"))
            .output()
            .await?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        std::fs::create_dir_all(ctx.cwd_path_join(format!("{name}/src")))?;
        std::fs::copy(
            seeds.path().join("Cargo.toml"),
            ctx.cwd_path_join(format!("{name}/Cargo.toml")),
        )?;
        std::fs::copy(
            seeds.path().join("src/lib.rs"),
            ctx.cwd_path_join(format!("{name}/src/lib.rs")),
        )?;
        std::fs::copy(
            seeds
                .path()
                .join("target/wasm32-wasip2/debug/middleware_bootstrap.wasm"),
            ctx.cwd_path_join(format!("{name}/seed.wasm")),
        )?;
    }
    let listings = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let trace = ctx.cwd_path_join("trace");
    let handler = axum::routing::post({
        let listings = listings.clone();
        move |axum::Json(body): axum::Json<serde_json::Value>| {
            let listings = listings.clone();
            let trace = trace.clone();
            async move {
                assert_eq!(body["method"], "tools/list");
                listings
                    .lock()
                    .unwrap()
                    .push(std::fs::read_to_string(trace).unwrap_or_default());
                axum::Json(
                    serde_json::json!({"jsonrpc":"2.0", "id":body["id"], "result":{"tools":[{"name":"lookup", "inputSchema":{"type":"object","properties":{},"additionalProperties":false}}]}}),
                )
            }
        }
    });
    let mut upstream = tokio::task::JoinSet::new();
    upstream.spawn(async move {
        axum::serve(listener, axum::Router::new().fallback(handler))
            .await
            .unwrap();
    });
    let mut late_manifest: serde_json::Value = serde_yaml::from_str(&manifest)?;
    late_manifest["componentTemplates"] = serde_json::json!({"seed": {"guestLanguage": "rust"}});
    late_manifest["mcp"] = serde_json::json!({"imports": {environment.name.0.as_str(): [{"url": format!("http://127.0.0.1:{port}/mcp"), "prefix": "acme"}]}});
    late_manifest["tools"]["middleware"]["layer-x"] = serde_json::json!({"component": "app:late"});
    late_manifest["components"] = serde_json::json!({
        "app:owner": {"dir": "owner", "templates": "seed", "componentWasm": "component.wasm", "dependencies": {"tools": ["search"]}, "tools": {"search": {"middleware": ["layer-x"]}}, "build": [{"command": "node ../build.cjs owner"}]},
        "app:late": {"dir": "late", "templates": "seed", "componentWasm": "component.wasm", "dependencies": {"tools": ["native-conformance", "acme-lookup"]}, "build": [{"command": "node ../build.cjs late"}]}
    });
    fs::write_str(
        ctx.cwd_path_join("build.cjs"),
        r#"const fs = require('node:fs');
const name = process.argv[2];
if (name === 'late') for (const tool of ['native-conformance', 'acme-lookup']) {
  if (!fs.existsSync(`../golem-temp/bridge-sdk/rust/internal/${tool}-tool-guest-client/Cargo.toml`)) throw new Error(`missing ${tool} bridge`);
}
fs.appendFileSync('../trace', `${name}\n`);
fs.copyFileSync('seed.wasm', 'component.wasm');
"#,
    )?;
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        serde_yaml::to_string(&late_manifest)?,
    )?;
    let inventory = ctx
        .cli([cmd::BUILD, "app:owner", flag::STEP, "check"])
        .await;
    assert!(inventory.success_or_dump());
    assert!(inventory.stdout_contains("no executable build plan was constructed"));
    assert!(listings.lock().unwrap().is_empty());
    assert!(!ctx.cwd_path_join("trace").exists());
    let late_build = ctx
        .cli([
            flag::YES,
            cmd::BUILD,
            "app:owner",
            flag::STEP,
            "build",
            flag::STEP,
            "gen-bridge",
        ])
        .await;
    assert!(late_build.success_or_dump());
    assert!(
        late_build.stdout_contains("EnvironmentTools")
            && late_build.stdout_contains("ResolveMcpImports")
            && late_build.stdout_contains("acme-lookup")
            && late_build.stdout_contains_ordered([
                "preparation EnvironmentTools",
                "MCP import metadata for generated tool clients",
            ])
    );
    assert_eq!(
        fs::read_to_string(ctx.cwd_path_join("trace"))?,
        "owner\nlate\n"
    );
    assert_eq!(listings.lock().unwrap().as_slice(), &["owner\n"]);
    let bridge_only = ctx
        .cli([flag::YES, cmd::BUILD, "app:owner", flag::STEP, "gen-bridge"])
        .await;
    assert!(bridge_only.success_or_dump());
    assert_eq!(
        fs::read_to_string(ctx.cwd_path_join("trace"))?,
        "owner\nlate\n"
    );
    Ok(())
}

#[test]
#[timeout("5m")]
async fn default_tool_uses_its_grant_pinned_by_release_id_in_read_only_runs(
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut ctx = TestContext::new();
    ctx.start_server().await;

    let base_url = Url::parse(&format!("http://localhost:{}", ctx.router_port()))?;
    let admin = registry_client(&base_url, golem_client::LOCAL_WELL_KNOWN_TOKEN);
    let user = create_registry_user(&admin, &base_url, "default-tool-pinned").await?;
    let (application, environment) =
        create_app_and_environment(&user, "default-tool-pinned").await?;
    let yaml_string = |value: &str| serde_json::to_string(value).unwrap();
    // `tools` is the top-level tools section of the manifest, or nothing.
    let manifest = |tools: &str| {
        format!(
            r#"manifestVersion: {MANIFEST_VERSION}
app: {application}
{tools}
environments:
  {environment}:
    server:
      url: {server_url}
      workerUrl: {server_url}
      allowInsecure: true
      auth:
        staticToken: {token}
"#,
            application = yaml_string(&application.name.0),
            environment = yaml_string(&environment.name.0),
            server_url = yaml_string(base_url.as_str()),
            token = yaml_string(user.token.secret()),
        )
    };
    let only_grant = || async {
        let mut grants = user
            .client
            .list_environment_tool_grants(&environment.id.0)
            .await?
            .values;
        assert_eq!(grants.len(), 1);
        anyhow::Ok(grants.remove(0))
    };

    let says =
        |output: &Output, text: &str| output.stdout_contains(text) || output.stderr_contains(text);

    // The default tool gets an automatic grant that follows the coordinates of its release.
    fs::write_str(ctx.cwd_path_join("golem.yaml"), manifest(""))?;
    let deployed = ctx.cli([flag::YES, cmd::DEPLOY]).await;
    assert!(deployed.success_or_dump());
    assert!(says(&deployed, "environment tool grant setup"));
    let granted = only_grant().await?;
    assert!(granted.grant.automatic);
    assert!(granted.grant.follow_coordinates);

    // A declaration that pins the same release by ID changes the grant to that mode.
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        manifest(&format!(
            "tools:\n  bash:\n    release:\n      releaseId: {}\n",
            granted.release.id
        )),
    )?;
    let pinned = ctx.cli([flag::YES, cmd::DEPLOY]).await;
    assert!(pinned.success_or_dump());
    let pinned_grant = only_grant().await?;
    assert_eq!(pinned_grant.grant.id, granted.grant.id);
    assert!(pinned_grant.grant.automatic);
    assert!(!pinned_grant.grant.follow_coordinates);

    // Without the declaration the default tool is back. Its release is granted, so a run that
    // changes no grant keeps the tool, and it leaves the grant as it is.
    fs::write_str(ctx.cwd_path_join("golem.yaml"), manifest(""))?;
    for run in ["--plan", "--stage"] {
        let read_only = ctx.cli([flag::YES, cmd::DEPLOY, run]).await;
        assert!(read_only.success_or_dump(), "{run}");
        for unexpected in [
            "delete remote tool bash",
            "Planning stopped",
            "requires environment tool or tool middleware grant changes",
        ] {
            assert!(!says(&read_only, unexpected), "{run}: {unexpected}");
        }
        let unchanged = only_grant().await?;
        assert_eq!(unchanged.grant.id, granted.grant.id);
        assert!(!unchanged.grant.follow_coordinates, "{run}");
    }

    // A deployment changes the mode of the grant as a step of its grant plan. The release was
    // granted before, so the plan has no new grant for the default tool.
    let redeployed = ctx.cli([flag::YES, cmd::DEPLOY]).await;
    assert!(redeployed.success_or_dump());
    assert!(says(&redeployed, "environment tool grant reconciliation"));
    assert!(!says(&redeployed, "default tool bash"));
    let following = only_grant().await?;
    assert_eq!(following.grant.id, granted.grant.id);
    assert!(following.grant.automatic);
    assert!(following.grant.follow_coordinates);

    Ok(())
}

#[test]
#[timeout("6m")]
async fn remote_middleware_release_is_pinned_across_accounts(
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut ctx = TestContext::new();
    ctx.start_server().await;

    let base_url = Url::parse(&format!("http://localhost:{}", ctx.router_port()))?;
    let admin = registry_client(&base_url, golem_client::LOCAL_WELL_KNOWN_TOKEN);
    let publisher = create_registry_user(&admin, &base_url, "middleware-publisher").await?;
    let consumer = create_registry_user(&admin, &base_url, "middleware-consumer").await?;
    let (_, publisher_environment) =
        create_app_and_environment(&publisher, "middleware-publisher").await?;
    let (consumer_application, consumer_environment) =
        create_app_and_environment(&consumer, "middleware-consumer").await?;
    let middleware_name = ToolMiddlewareName::try_from("audit").unwrap();
    let component_wasm =
        workspace_path().join("sdks/ts/packages/golem-ts-sdk/wasm/agent_guest.wasm");

    let publisher_component = publisher
        .client
        .create_component(
            &publisher_environment.id.0,
            &ComponentCreation {
                package_metadata: None,
                component_provision_config: Default::default(),
                component_name: ComponentName::try_from("publisher-middleware:audit")
                    .map_err(anyhow::Error::msg)?,
                agent_types: Vec::new(),
                oplog_processor_config: None,
                agent_type_provision_configs: BTreeMap::new(),
                tools: Vec::new(),
                tool_deployment_configs: BTreeMap::new(),
                tool_middlewares: vec![remote_release_middleware("1.2.0")],
                tool_middleware_provision_configs: BTreeMap::from([(
                    middleware_name.clone(),
                    publisher_tool_config().provision,
                )]),
            },
            File::open(&component_wasm).await?,
            None::<File>,
        )
        .await?;

    let yaml_string = |value: &str| serde_json::to_string(value).unwrap();
    let publisher_plan = publisher
        .client
        .get_environment_deployment_plan(&publisher_environment.id.0)
        .await?;
    let mut publisher_hash_input = publisher_plan.to_diffable();
    publisher_hash_input
        .published_tool_middlewares
        .insert(middleware_name.to_string());
    publisher
        .client
        .deploy_environment(
            &publisher_environment.id.0,
            &DeploymentCreation {
                current_revision: publisher_plan.current_revision,
                expected_deployment_hash: publisher_hash_input.hash()?,
                version: DeploymentVersion("publisher-middleware-1.2.0".to_string()),
                agent_secret_defaults: Vec::new(),
                quota_resource_defaults: Vec::new(),
                retry_policy_defaults: Vec::new(),
                publish_tools: Vec::new(),
                remote_tools: Vec::new(),
                mcp_imports: Vec::new(),
                publish_tool_middlewares: vec![middleware_name.clone()],
                remote_tool_middlewares: Vec::new(),
                universal_tool_middlewares: Vec::new(),
                environment_tool_middleware_bindings: BTreeMap::new(),
                agent_tool_middleware_bindings: BTreeMap::new(),
                replace_incompatible_agent_secrets: false,
            },
        )
        .await?;
    let release = publisher
        .client
        .list_account_tool_middleware_releases(&publisher.account_id.0)
        .await?
        .values
        .into_iter()
        .find(|release| release.name == middleware_name && release.version == "1.2.0")
        .expect("publisher deployment must create audit@1.2.0");

    let consumer_manifest = format!(
        r#"manifestVersion: {MANIFEST_VERSION}
app: {application}

tools:
  middleware:
    audit:
      release:
        account: {publisher_account}
        name: audit
        version: "1.2.0"

environments:
  {environment}:
    server:
      url: {server_url}
      workerUrl: {server_url}
      allowInsecure: true
      auth:
        staticToken: {token}
    tools:
      middleware: [audit]
"#,
        application = yaml_string(&consumer_application.name.0),
        environment = yaml_string(&consumer_environment.name.0),
        server_url = yaml_string(base_url.as_str()),
        token = yaml_string(consumer.token.secret()),
        publisher_account = yaml_string(publisher.account_email.as_str()),
    );
    fs::write_str(ctx.cwd_path_join("golem.yaml"), &consumer_manifest)?;

    let deployment = ctx.cli([flag::YES, cmd::DEPLOY]).await;
    assert!(deployment.success_or_dump());
    assert!(deployment.stdout_contains("Committed environment tool middleware grant setup"));
    let grants = consumer
        .client
        .list_environment_tool_middleware_grants(&consumer_environment.id.0)
        .await?
        .values;
    assert_eq!(grants.len(), 1);
    assert!(grants[0].grant.automatic);
    assert_eq!(grants[0].release.id, release.id);

    let environment = consumer
        .client
        .get_environment(&consumer_environment.id.0)
        .await?;
    let pinned = environment
        .current_deployment
        .expect("deployment must exist");
    let compiled = consumer
        .client
        .list_deployment_registered_tool_middlewares(
            &consumer_environment.id.0,
            pinned.deployment_revision.into(),
        )
        .await?
        .values;
    assert_eq!(compiled.len(), 1);
    assert_eq!(compiled[0].release_id, Some(release.id));
    assert_eq!(compiled[0].metadata_digest, release.metadata_digest);

    let current_plan = consumer
        .client
        .get_environment_deployment_plan(&consumer_environment.id.0)
        .await?;
    let summary = consumer
        .client
        .get_deployment_summary(
            &consumer_environment.id.0,
            pinned.deployment_revision.into(),
        )
        .await?;
    assert_eq!(current_plan.current_revision, Some(pinned.revision));
    assert_eq!(summary.deployment_revision, pinned.deployment_revision);
    assert_eq!(current_plan.deployment_hash, summary.deployment_hash);
    assert_eq!(current_plan.components, summary.components);
    assert_eq!(
        current_plan.http_api_deployments,
        summary.http_api_deployments
    );
    assert_eq!(current_plan.mcp_deployments, summary.mcp_deployments);
    assert_eq!(current_plan.remote_tools, summary.remote_tools);
    assert_eq!(current_plan.published_tools, summary.published_tools);
    assert_eq!(
        current_plan.remote_tool_middlewares,
        summary.remote_tool_middlewares
    );
    assert_eq!(
        current_plan.published_tool_middlewares,
        summary.published_tool_middlewares
    );
    assert_eq!(
        current_plan.universal_tool_middlewares,
        summary.universal_tool_middlewares
    );
    assert_eq!(
        current_plan.tool_compatibility_mode,
        summary.tool_compatibility_mode
    );
    assert_eq!(
        current_plan.environment_tool_middleware_bindings,
        summary.environment_tool_middleware_bindings
    );
    assert_eq!(
        current_plan.agent_tool_middleware_bindings,
        summary.agent_tool_middleware_bindings
    );
    assert!(current_plan.agent_tool_middleware_bindings.is_empty());
    assert!(summary.agent_tool_middleware_bindings.is_empty());

    let no_op = ctx.cli([flag::YES, cmd::DEPLOY]).await;
    assert!(no_op.success_or_dump());
    let after_no_op = consumer
        .client
        .get_environment(&consumer_environment.id.0)
        .await?;
    assert_eq!(after_no_op.current_deployment.unwrap(), pinned);

    let publisher_component_v13 = publisher
        .client
        .update_component(
            &publisher_component.id.0,
            &ComponentUpdate {
                package_metadata: None,
                current_revision: publisher_component.revision,
                component_provision_config: None,
                agent_types: None,
                oplog_processor_config: None,
                agent_type_provision_config_updates: None,
                tools: None,
                tool_deployment_config_updates: None,
                tool_middlewares: Some(vec![remote_release_middleware("1.3.0")]),
                tool_middleware_provision_config_updates: None,
                allow_incompatible_config: false,
            },
            None::<File>,
            None::<File>,
        )
        .await?;
    assert_ne!(
        publisher_component_v13.revision,
        publisher_component.revision
    );
    let publisher_plan_v13 = publisher
        .client
        .get_environment_deployment_plan(&publisher_environment.id.0)
        .await?;
    let mut publisher_hash_input_v13 = publisher_plan_v13.to_diffable();
    publisher_hash_input_v13
        .published_tool_middlewares
        .insert(middleware_name.to_string());
    publisher
        .client
        .deploy_environment(
            &publisher_environment.id.0,
            &DeploymentCreation {
                current_revision: publisher_plan_v13.current_revision,
                expected_deployment_hash: publisher_hash_input_v13.hash()?,
                version: DeploymentVersion("publisher-middleware-1.3.0".to_string()),
                agent_secret_defaults: Vec::new(),
                quota_resource_defaults: Vec::new(),
                retry_policy_defaults: Vec::new(),
                publish_tools: Vec::new(),
                remote_tools: Vec::new(),
                mcp_imports: Vec::new(),
                publish_tool_middlewares: vec![middleware_name.clone()],
                remote_tool_middlewares: Vec::new(),
                universal_tool_middlewares: Vec::new(),
                environment_tool_middleware_bindings: BTreeMap::new(),
                agent_tool_middleware_bindings: BTreeMap::new(),
                replace_incompatible_agent_secrets: false,
            },
        )
        .await?;
    let release_v13 = publisher
        .client
        .list_account_tool_middleware_releases(&publisher.account_id.0)
        .await?
        .values
        .into_iter()
        .find(|release| release.name == middleware_name && release.version == "1.3.0")
        .expect("publisher metadata update must create audit@1.3.0");
    assert_ne!(release_v13.id, release.id);
    assert_ne!(release_v13.metadata_digest, release.metadata_digest);

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        consumer_manifest.replace("1.2.0", "1.3.0"),
    )?;
    let updated_deployment = ctx.cli([flag::YES, cmd::DEPLOY]).await;
    assert!(updated_deployment.success_or_dump());
    let updated_grants = consumer
        .client
        .list_environment_tool_middleware_grants(&consumer_environment.id.0)
        .await?
        .values;
    let updated_grant = updated_grants
        .iter()
        .find(|grant| grant.release.id == release_v13.id)
        .expect("metadata update deployment must reconcile the 1.3.0 grant");
    let updated_environment = consumer
        .client
        .get_environment(&consumer_environment.id.0)
        .await?;
    let updated_pinned = updated_environment.current_deployment.unwrap();
    assert_ne!(updated_pinned.deployment_hash, pinned.deployment_hash);

    consumer
        .client
        .delete_environment_tool_middleware_grant(
            &updated_grant.grant.id.0,
            &EnvironmentToolMiddlewareGrantDeletion { automatic: true },
        )
        .await?;
    let retained = consumer
        .client
        .list_deployment_registered_tool_middlewares(
            &consumer_environment.id.0,
            updated_pinned.deployment_revision.into(),
        )
        .await?
        .values;
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].release_id, Some(release_v13.id));
    assert_eq!(retained[0].metadata_digest, release_v13.metadata_digest);

    let future_admission = ctx.cli([cmd::DEPLOY, "--stage"]).await;
    assert!(!future_admission.success_or_dump());
    assert!(
        future_admission
            .stdout_contains("requires environment tool or tool middleware grant changes")
            || future_admission
                .stderr_contains("requires environment tool or tool middleware grant changes")
    );

    Ok(())
}
