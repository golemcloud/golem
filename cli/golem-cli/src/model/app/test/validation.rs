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

use super::{
    load_app_errors, load_app_for_env, parse_component_name, resolve_agents_for, selector,
};
use crate::fs;
use crate::model::app::{
    Application, ApplicationPreload, ComponentDependency, SubjectSource, ToolName,
    includes_from_yaml_file,
};
use crate::model::app_raw;
use golem_common::model::domain_registration::Domain;
use golem_common::model::environment::EnvironmentName;
use golem_common::model::http_api_deployment::HttpApiDeploymentScheme;
use indoc::indoc;
use pretty_assertions::assert_eq;
use std::collections::BTreeSet;
use test_r::test;

#[test]
fn remote_release_manifest_validation_reports_invalid_references() {
    let errors = load_app_errors(indoc! { r#"
        app: hello-app
        environments:
          local:
            server: local
        toolReleases:
          local:
            remote-tool: {}
            missing-tool: {}
        components:
          app:consumer:
            componentWasm: consumer.wasm
            dependencies:
              tools:
                - missing-remote-release
                - local-tool
        tools:
          local-tool: {}
          remote-tool:
            component: app:consumer
            release:
              account: publisher@example.com
              name: other-tool
              version: "1"
    "# });

    for expected in [
        "cannot publish remote tool",
        "publishes undeclared tool",
        "name-only dependency",
    ] {
        assert!(
            errors.iter().any(|error| error.contains(expected)),
            "missing {expected:?} in {errors:#?}"
        );
    }

    for expected_code in [
        "InvalidProvision",
        "MissingDeclaration",
        "InvalidDeclaration",
    ] {
        assert!(
            errors.iter().any(|error| error.contains(expected_code)),
            "missing structured issue code {expected_code:?} in {errors:#?}"
        );
    }
}

#[test]
fn name_only_tool_dependency_uses_declared_local_component() {
    let source = indoc! { r#"
        app: hello-app
        environments:
          local:
            server: local
        components:
          app:provider-a:
            componentWasm: provider-a.wasm
          app:provider-b:
            componentWasm: provider-b.wasm
          app:consumer:
            componentWasm: consumer.wasm
            dependencies:
              tools:
                - search
        tools:
          search:
            component: app:provider-b
    "# };

    let (app, _) = load_app_for_env(source, "local", &[]);
    let component_name = parse_component_name("app:consumer");
    let component = app.component(&component_name);
    let dependencies = &component.properties().dependencies;

    assert!(matches!(
        dependencies.as_slice(),
        [ComponentDependency::Tool {
            source: SubjectSource::Local { component_name },
            tool_name,
        }] if component_name.as_str() == "app:provider-b" && tool_name.as_str() == "search"
    ));
}

#[test]
fn name_only_tool_dependency_rejects_declared_self_dependency() {
    let errors = load_app_errors(indoc! { r#"
        app: hello-app
        environments:
          local:
            server: local
        components:
          app:provider:
            componentWasm: provider.wasm
            dependencies:
              tools:
                - search
        tools:
          search:
            component: app:provider
    "# });

    assert!(errors.iter().any(|error| {
        error.contains("app:provider")
            && error.contains("cannot depend on its own guest bridge SDK")
    }));
}

#[test]
fn remote_tool_template_rejects_component_bound_variables() {
    let source = indoc! { r#"
        app: hello-app
        environments:
          local:
            server: local
        componentTemplates:
          component-build:
            componentWasm: "{{ componentDir }}/tool.wasm"
        tools:
          remote-tool:
            release:
              account: publisher@example.com
              name: remote-tool
              version: "1.0.0"
            templates: component-build
    "# };

    let (app, _) = load_app_for_env(source, "local", &[]);
    let error = format!(
        "{:#}",
        app.resolve_remote_tool_provision(&ToolName::try_from("remote-tool").unwrap())
            .unwrap_err()
    );

    for expected in ["componentDir", "component-build", "remote-tool"] {
        assert!(
            error.contains(expected),
            "missing {expected:?} in {error:?}"
        );
    }
}

#[test]
fn remote_release_declaration_alias_preserves_published_identity() {
    let (app, _dir) = load_app_for_env(
        indoc! {r#"
        app: release-alias
        environments:
          local: { server: local }
        tools:
          report-west:
            release:
              account: publisher@example.com
              name: report
              version: "1.0.0"
    "#},
        "local",
        &[],
    );
    let alias = ToolName::try_from("report-west").unwrap();
    let reference = app.remote_release_reference(&alias).unwrap();
    assert!(
        matches!(reference, app_raw::RegistrySubject::ByCoordinates(reference) if reference.name == "report")
    );
    assert_eq!(app.remote_release_references().next().unwrap().0, &alias);
}

#[test]
fn component_dependencies_reject_malformed_shortcut() {
    let errors = load_app_errors(indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        components:
          app:provider:
            componentWasm: provider.wasm

          app:main:
            componentWasm: dummy-component.wasm
            dependencies:
              agents:
                - ShoppingCart
    "# });

    assert_eq!(errors.len(), 1);
    assert!(
        errors[0].contains("Expected 'component/name'"),
        "unexpected error: {}",
        errors[0]
    );
}

#[test]
fn component_dependencies_reject_self_dependency() {
    let errors = load_app_errors(indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        components:
          app:main:
            componentWasm: dummy-component.wasm
            dependencies:
              agents:
                - app:main/ShoppingCart
    "# });

    assert_eq!(errors.len(), 1);
    assert!(
        errors[0].contains("cannot depend on its own guest bridge SDK"),
        "unexpected error: {}",
        errors[0]
    );
}

#[test]
fn component_dependencies_reject_unknown_provider_component() {
    let errors = load_app_errors(indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        components:
          app:main:
            componentWasm: dummy-component.wasm
            dependencies:
              agents:
                - app:missing/ShoppingCart
    "# });

    assert_eq!(errors.len(), 1);
    assert!(
        errors[0].contains("depends on unknown component app:missing"),
        "unexpected error: {}",
        errors[0]
    );
}

#[test]
fn component_files_reject_duplicate_target_paths() {
    let errors = load_app_errors(indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        components:
          app:main:
            componentWasm: dummy-component.wasm
            files:
              - sourcePath: a.txt
                targetPath: /data/shared.txt
              - sourcePath: b.txt
                targetPath: /data/shared.txt
    "# });

    assert_eq!(errors.len(), 1, "unexpected errors: {errors:?}");
    assert!(
        errors[0].contains("same target path") && errors[0].contains("/data/shared.txt"),
        "unexpected error: {}",
        errors[0]
    );
}

#[test]
fn an_agent_and_a_tool_cannot_declare_files_in_their_reserved_directories() {
    let errors = load_app_errors(indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        components:
          app:main:
            componentWasm: dummy-component.wasm

        agents:
          Counter:
            files:
              - sourcePath: a.txt
                targetPath: /etc/CounterX/a.txt
              - sourcePath: a.txt
                targetPath: /tmp/Counter/a.txt
            presets:
              special:
                files:
                  - sourcePath: b.txt
                    targetPath: /data/../etc/Counter/b.txt

        tools:
          grep:
            files:
              - sourcePath: c.txt
                targetPath: /etc/grep
              - sourcePath: d.txt
                targetPath: /etc/Counter/d.txt
              - sourcePath: e.txt
                targetPath: /tmp/grep/e.txt
            presets:
              special:
                files:
                  - sourcePath: f.txt
                    targetPath: /mnt/grep/f.txt
                  - sourcePath: g.txt
                    targetPath: /mnt/g.txt
    "# });

    assert_eq!(errors.len(), 4, "unexpected errors: {errors:?}");
    for path in [
        "/etc/Counter/b.txt",
        "/etc/grep",
        "/tmp/grep/e.txt",
        "/mnt/grep/f.txt",
    ] {
        assert!(
            errors.iter().any(|error| error.contains(path)),
            "{path}: {errors:?}"
        );
    }
}

#[test]
fn test_agent_resolution_fails_on_unknown_template() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        components:
          app:main:
            componentWasm: dummy-component.wasm

        agents:
          test-agent:
            templates: missing-template
    "# };

    let (app, _app_tmp_dir) = load_app_for_env(source, "local", &[]);

    let err = resolve_agents_for(&app, "app:main", "test-agent").unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.contains("missing-template"),
        "error should mention missing template: {message}"
    );
    assert!(
        message.contains("test-agent"),
        "error should mention agent name: {message}"
    );
}

#[test]
fn test_agent_resolution_fails_on_duplicate_template_layer() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        componentTemplates:
          shared-template:
            config:
              source: template

        components:
          app:main:
            componentWasm: dummy-component.wasm

        agents:
          test-agent:
            templates: [shared-template, shared-template]
    "# };

    let (app, _app_tmp_dir) = load_app_for_env(source, "local", &[]);

    let err = resolve_agents_for(&app, "app:main", "test-agent").unwrap_err();
    let message = strip_ansi_escapes::strip_str(format!("{err:#}"));
    assert!(
        message.contains(
            "Template shared-template is inherited by agent test-agent through multiple paths"
        ),
        "error should mention the duplicate template: {message}"
    );
}

#[test]
fn deployment_subdomains_resolve_for_local_and_cloud() {
    let source = indoc! { r#"
        app: hello-app

        localServer:
          customRequestPort: 9016
          mcpPort: 9017

        environments:
          local:
            server: local
          implicit:
            default: true
          cloud:
            server: cloud

        httpApi:
          deployments:
            local:
              - subdomain: hello-api
            implicit:
              - subdomain: implicit-api
            cloud:
              - subdomain: hello-api

        mcp:
          deployments:
            local:
              - subdomain: hello-mcp
                agents:
                  Echo: {}
            implicit:
              - subdomain: implicit-mcp
                agents:
                  Echo: {}
            cloud:
              - subdomain: hello-mcp
                agents:
                  Echo: {}
    "# };

    let (app, _app_tmp_dir) = load_app_for_env(source, "local", &[]);

    assert!(
        app.http_api_deployments(&EnvironmentName("local".to_string()))
            .unwrap()
            .contains_key(&Domain("hello-api.localhost:9016".to_string()))
    );
    assert!(
        app.http_api_deployments(&EnvironmentName("cloud".to_string()))
            .unwrap()
            .contains_key(&Domain("hello-api.apps.golem.cloud".to_string()))
    );
    assert!(
        app.http_api_deployments(&EnvironmentName("implicit".to_string()))
            .unwrap()
            .contains_key(&Domain("implicit-api.localhost:9016".to_string()))
    );
    assert!(
        app.mcp_deployments(&EnvironmentName("local".to_string()))
            .unwrap()
            .contains_key(&Domain("hello-mcp.localhost:9017".to_string()))
    );
    assert!(
        app.mcp_deployments(&EnvironmentName("cloud".to_string()))
            .unwrap()
            .contains_key(&Domain("hello-mcp.mcps.golem.cloud".to_string()))
    );
    assert!(
        app.mcp_deployments(&EnvironmentName("implicit".to_string()))
            .unwrap()
            .contains_key(&Domain("implicit-mcp.localhost:9017".to_string()))
    );
}

#[test]
fn http_api_schemes_resolve_from_environment_and_allow_overrides() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local
          implicit: {}
          cloud:
            server: cloud
          custom:
            server:
              url: https://management.example.com
              workerUrl: https://workers.example.com
              auth:
                staticToken: token

        httpApi:
          deployments:
            local:
              - domain: local.example.com
              - domain: secure-local.example.com
                scheme: https
            implicit:
              - domain: implicit.example.com
            cloud:
              - domain: cloud.example.com
              - domain: insecure-cloud.example.com
                scheme: http
            custom:
              - domain: custom.example.com
                scheme: http
    "# };

    let (app, _app_tmp_dir) = load_app_for_env(source, "local", &[]);
    let scheme = |environment: &str, domain: &str| {
        app.http_api_deployments(&EnvironmentName(environment.to_string()))
            .unwrap()
            .get(&Domain(domain.to_string()))
            .unwrap()
            .value
            .scheme
    };

    assert_eq!(
        scheme("local", "local.example.com"),
        HttpApiDeploymentScheme::Http
    );
    assert_eq!(
        scheme("implicit", "implicit.example.com"),
        HttpApiDeploymentScheme::Http
    );
    assert_eq!(
        scheme("cloud", "cloud.example.com"),
        HttpApiDeploymentScheme::Https
    );
    assert_eq!(
        scheme("local", "secure-local.example.com"),
        HttpApiDeploymentScheme::Https
    );
    assert_eq!(
        scheme("cloud", "insecure-cloud.example.com"),
        HttpApiDeploymentScheme::Http
    );
    assert_eq!(
        scheme("custom", "custom.example.com"),
        HttpApiDeploymentScheme::Http
    );
}

#[test]
fn deployment_domains_keep_full_domains_unchanged() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        httpApi:
          deployments:
            local:
              - domain: api.example.com

        mcp:
          deployments:
            local:
              - domain: mcp.example.com
                agents:
                  Echo: {}
    "# };

    let (app, _app_tmp_dir) = load_app_for_env(source, "local", &[]);

    assert!(
        app.http_api_deployments(&EnvironmentName("local".to_string()))
            .unwrap()
            .contains_key(&Domain("api.example.com".to_string()))
    );
    assert!(
        app.mcp_deployments(&EnvironmentName("local".to_string()))
            .unwrap()
            .contains_key(&Domain("mcp.example.com".to_string()))
    );
}

#[test]
fn deployment_domains_must_be_canonical() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        httpApi:
          deployments:
            local:
              - domain: API.example.com

        mcp:
          deployments:
            local:
              - domain: mcp.example.com.
                agents:
                  Echo: {}
    "# };

    let errors = load_app_errors(source);

    assert_eq!(errors.len(), 2, "\n{}", errors.join("\n\n"));
    assert!(
        errors
            .iter()
            .any(|error| error.contains("API.example.com") && error.contains("api.example.com")),
        "\n{}",
        errors.join("\n\n")
    );
    assert!(
        errors
            .iter()
            .any(|error| error.contains("mcp.example.com.")),
        "\n{}",
        errors.join("\n\n")
    );
}

#[test]
fn a_domain_cannot_hold_both_an_http_api_and_an_mcp_deployment() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        httpApi:
          deployments:
            local:
              - domain: shared.example.com

        mcp:
          deployments:
            local:
              - domain: shared.example.com
                agents:
                  Echo: {}
    "# };

    let errors = load_app_errors(source);

    assert_eq!(errors.len(), 1, "\n{}", errors.join("\n\n"));
    assert!(
        errors[0].contains("shared.example.com")
            && errors[0].contains("both an HTTP API deployment and an MCP deployment"),
        "{}",
        errors[0]
    );
}

#[test]
fn an_agent_type_cannot_be_deployed_to_multiple_http_api_domains_in_one_environment() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        httpApi:
          deployments:
            local:
              - domain: app.example.com
                agents:
                  Echo: {}
                  Other: {}
              - domain: sandbox.example.com
                agents:
                  Echo: {}
    "# };

    let errors = load_app_errors(source);

    assert_eq!(errors.len(), 1, "\n{}", errors.join("\n\n"));
    assert!(
        errors[0].contains("Echo")
            && errors[0].contains("local")
            && errors[0].contains("app.example.com")
            && errors[0].contains("sandbox.example.com")
            && errors[0].contains("one domain per environment"),
        "{}",
        errors[0]
    );
}

#[test]
fn deployments_for_the_same_domain_are_merged() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        httpApi:
          deployments:
            local:
              - subdomain: app
                agents:
                  First: {}
                tools:
                  ledger:
                    include: [ledger.post]
              - domain: app.localhost:9006
                agents:
                  Second: {}
                  First: {}
                tools:
                  ledger:
                    include: [ledger.post]
                  archive: {}

        mcp:
          deployments:
            local:
              - subdomain: tools
                agents:
                  First: {}
              - subdomain: tools
                agents:
                  Second: {}
    "# };

    let (app, _app_tmp_dir) = load_app_for_env(source, "local", &[]);
    let local = EnvironmentName("local".to_string());

    let http_api = app.http_api_deployments(&local).unwrap();
    assert_eq!(http_api.len(), 1);
    let tools = &http_api[&Domain("app.localhost:9006".to_string())]
        .value
        .tools;
    assert_eq!(
        tools.keys().map(|tool| tool.as_str()).collect::<Vec<_>>(),
        vec!["archive", "ledger"]
    );
    assert_eq!(
        tools[&golem_common::model::tool::ToolName::try_from("ledger").unwrap()].include,
        Some(vec!["ledger.post".into()])
    );
    let agents = &http_api[&Domain("app.localhost:9006".to_string())]
        .value
        .agents;
    assert_eq!(
        agents
            .keys()
            .map(|agent| agent.0.as_str())
            .collect::<Vec<_>>(),
        vec!["First", "Second"]
    );

    let mcp = app.mcp_deployments(&local).unwrap();
    assert_eq!(mcp.len(), 1);
    let agents = &mcp[&Domain("tools.localhost:9007".to_string())]
        .value
        .agents;
    assert_eq!(
        agents
            .keys()
            .map(|agent| agent.0.as_str())
            .collect::<Vec<_>>(),
        vec!["First", "Second"]
    );
}

#[test]
fn deployments_for_the_same_domain_must_not_conflict() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        httpApi:
          deployments:
            local:
              - domain: app.example.com
                agents:
                  First:
                    testSessionHeaderName: X-Test-Auth
                tools:
                  ledger:
                    include: [ledger.post]
              - domain: app.example.com
                agents:
                  First: {}
                tools:
                  ledger:
                    exclude: [ledger.close]
              - domain: other.example.com
              - domain: other.example.com
                webhookUrl: /hooks
    "# };

    let errors = load_app_errors(source);

    assert_eq!(errors.len(), 3, "\n{}", errors.join("\n\n"));
    assert!(
        errors
            .iter()
            .any(|error| error.contains("ledger") && error.contains("different options")),
        "{}",
        errors.join("\n\n")
    );
    assert!(
        errors.iter().any(|error| error.contains("First")
            && error.contains("app.example.com")
            && error.contains("different options")),
        "\n{}",
        errors.join("\n\n")
    );
    assert!(
        errors
            .iter()
            .any(|error| error.contains("other.example.com")
                && error.contains("different scheme, webhookUrl or openapiEndpoint")),
        "\n{}",
        errors.join("\n\n")
    );
}

#[test]
fn an_agent_type_can_be_deployed_to_one_http_api_domain_in_each_environment() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local
          staging:
            server: local

        httpApi:
          deployments:
            local:
              - domain: app.example.com
                agents:
                  Echo: {}
            staging:
              - domain: staging.example.com
                agents:
                  Echo: {}
    "# };

    let errors = load_app_errors(source);

    assert!(errors.is_empty(), "\n{}", errors.join("\n\n"));
}

#[test]
fn deployment_subdomains_use_default_local_ports_without_local_server() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        httpApi:
          deployments:
            local:
              - subdomain: hello-api

        mcp:
          deployments:
            local:
              - subdomain: hello-mcp
                agents:
                  Echo: {}
    "# };

    let (app, _app_tmp_dir) = load_app_for_env(source, "local", &[]);

    assert!(
        app.http_api_deployments(&EnvironmentName("local".to_string()))
            .unwrap()
            .contains_key(&Domain("hello-api.localhost:9006".to_string()))
    );
    assert!(
        app.mcp_deployments(&EnvironmentName("local".to_string()))
            .unwrap()
            .contains_key(&Domain("hello-mcp.localhost:9007".to_string()))
    );
}

#[test]
fn local_server_rejects_zero_manifest_ports() {
    let source = indoc! { r#"
        app: hello-app

        localServer:
          routerPort: 0
          customRequestPort: 0
          mcpPort: 0
          portsFile: .golem/ports.json

        environments:
          local:
            server: local
    "# };

    let tmp_dir = tempfile::tempdir().unwrap();
    let golem_yaml_path = tmp_dir.path().join("golem.yaml");
    fs::write(&golem_yaml_path, source).unwrap();
    let raw_apps = vec![
        app_raw::ApplicationWithSource::from_yaml_file(&golem_yaml_path)
            .expect("raw manifest should parse"),
    ];

    let (app_name_and_envs, warns, errors) =
        Application::preload_from_raw_apps(&raw_apps).into_product();
    assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
    assert!(app_name_and_envs.is_none());
    assert_eq!(errors.len(), 3, "\n{}", errors.join("\n\n"));
    assert!(
        errors
            .iter()
            .any(|error| error.contains("localServer.routerPort")
                && error.contains("--router-port 0")),
        "\n{}",
        errors.join("\n\n")
    );
    assert!(
        errors
            .iter()
            .any(|error| error.contains("localServer.customRequestPort")
                && error.contains("--custom-request-port 0")),
        "\n{}",
        errors.join("\n\n")
    );
    assert!(
        errors
            .iter()
            .any(|error| error.contains("localServer.mcpPort") && error.contains("--mcp-port 0")),
        "\n{}",
        errors.join("\n\n")
    );
}

#[test]
fn local_server_rejects_non_ipv4_router_addr() {
    let source = indoc! { r#"
        app: hello-app

        localServer:
          routerAddr: localhost

        environments:
          local:
            server: local
    "# };

    let tmp_dir = tempfile::tempdir().unwrap();
    let golem_yaml_path = tmp_dir.path().join("golem.yaml");
    fs::write(&golem_yaml_path, source).unwrap();
    let raw_apps = vec![
        app_raw::ApplicationWithSource::from_yaml_file(&golem_yaml_path)
            .expect("raw manifest should parse"),
    ];

    let (app_name_and_envs, warns, errors) =
        Application::preload_from_raw_apps(&raw_apps).into_product();
    assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
    assert!(app_name_and_envs.is_none());
    assert_eq!(errors.len(), 1, "\n{}", errors.join("\n\n"));
    assert!(
        errors[0].contains("localServer.routerAddr") && errors[0].contains("localhost"),
        "\n{}",
        errors[0]
    );
}

#[test]
fn local_server_accepts_ipv4_router_addr() {
    let source = indoc! { r#"
        app: hello-app

        localServer:
          routerAddr: 0.0.0.0
          routerPort: 9881

        environments:
          local:
            server: local
    "# };

    let tmp_dir = tempfile::tempdir().unwrap();
    let golem_yaml_path = tmp_dir.path().join("golem.yaml");
    fs::write(&golem_yaml_path, source).unwrap();
    let raw_apps = vec![
        app_raw::ApplicationWithSource::from_yaml_file(&golem_yaml_path)
            .expect("raw manifest should parse"),
    ];

    let (preload, warns, errors) = Application::preload_from_raw_apps(&raw_apps).into_product();
    assert!(errors.is_empty(), "\n{}", errors.join("\n\n"));
    assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
    let preload = preload.expect("manifest should preload");
    let local_server = preload.local_server.expect("localServer should be present");
    assert_eq!(local_server.value.router_addr.as_deref(), Some("0.0.0.0"));
}

#[test]
fn deployment_subdomains_reject_invalid_values() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        httpApi:
          deployments:
            local:
              - subdomain: hello.api
              - subdomain: Hello
              - subdomain: http://hello
    "# };

    let tmp_dir = tempfile::tempdir().unwrap();
    let golem_yaml_path = tmp_dir.path().join("golem.yaml");
    fs::write(&golem_yaml_path, source).unwrap();
    let raw_apps = vec![
        app_raw::ApplicationWithSource::from_yaml_file(&golem_yaml_path)
            .expect("raw manifest should parse"),
    ];

    let (app_name_and_envs, warns, errors) =
        Application::preload_from_raw_apps(&raw_apps).into_product();
    assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
    assert!(errors.is_empty(), "\n{}", errors.join("\n\n"));
    let Some(ApplicationPreload {
        application_name,
        environments,
        local_server,
        version: _,
    }) = app_name_and_envs
    else {
        panic!("expected Some(ApplicationPreload)")
    };

    let (_app, warns, errors) = Application::from_raw_apps(
        std::env::current_dir().unwrap(),
        application_name,
        environments,
        local_server,
        selector("local", &[]),
        raw_apps,
    )
    .into_product();

    assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
    assert_eq!(errors.len(), 3, "\n{}", errors.join("\n\n"));
    assert!(
        errors
            .iter()
            .all(|error| error.contains("Invalid deployment subdomain"))
    );
}

#[test]
fn deployment_subdomains_reject_custom_server_environments() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          custom:
            server:
              url: http://localhost:9881
              workerUrl: http://localhost:9881
              allowInsecure: true
              auth:
                staticToken: token

        httpApi:
          deployments:
            custom:
              - subdomain: hello-api
    "# };

    let tmp_dir = tempfile::tempdir().unwrap();
    let golem_yaml_path = tmp_dir.path().join("golem.yaml");
    fs::write(&golem_yaml_path, source).unwrap();
    let raw_apps = vec![
        app_raw::ApplicationWithSource::from_yaml_file(&golem_yaml_path)
            .expect("raw manifest should parse"),
    ];

    let (app_name_and_envs, warns, errors) =
        Application::preload_from_raw_apps(&raw_apps).into_product();
    assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
    assert!(errors.is_empty(), "\n{}", errors.join("\n\n"));
    let Some(ApplicationPreload {
        application_name,
        environments,
        local_server,
        version: _,
    }) = app_name_and_envs
    else {
        panic!("expected Some(ApplicationPreload)")
    };

    let (_app, warns, errors) = Application::from_raw_apps(
        std::env::current_dir().unwrap(),
        application_name,
        environments,
        local_server,
        selector("custom", &[]),
        raw_apps,
    )
    .into_product();

    assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
    assert_eq!(errors.len(), 1, "\n{}", errors.join("\n\n"));
    assert!(
        errors[0].contains("Cannot use HTTP API deployment subdomain"),
        "\n{}",
        errors.join("\n\n")
    );
}

#[test]
fn http_api_deployment_requires_explicit_scheme_for_custom_server() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          custom:
            server:
              url: https://management.example.com
              workerUrl: https://workers.example.com
              auth:
                staticToken: token

        httpApi:
          deployments:
            custom:
              - domain: api.example.com
    "# };

    let tmp_dir = tempfile::tempdir().unwrap();
    let golem_yaml_path = tmp_dir.path().join("golem.yaml");
    fs::write(&golem_yaml_path, source).unwrap();
    let raw_apps = vec![
        app_raw::ApplicationWithSource::from_yaml_file(&golem_yaml_path)
            .expect("raw manifest should parse"),
    ];
    let (preload, warns, errors) = Application::preload_from_raw_apps(&raw_apps).into_product();
    assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
    assert!(errors.is_empty(), "\n{}", errors.join("\n\n"));
    let preload = preload.expect("manifest should preload");

    let (_app, warns, errors) = Application::from_raw_apps(
        std::env::current_dir().unwrap(),
        preload.application_name,
        preload.environments,
        preload.local_server,
        selector("custom", &[]),
        raw_apps,
    )
    .into_product();

    assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
    assert_eq!(errors.len(), 1, "\n{}", errors.join("\n\n"));
    assert!(errors[0].contains("must define an explicit"));
    assert!(errors[0].contains("not inferred from the custom server management URL"));
}

#[test]
fn conflicting_domain_fields_also_report_the_invalid_subdomain_and_source() {
    let errors = load_app_errors(indoc! { r#"
        app: hello-app
        environments:
          local:
            server: local
        httpApi:
          deployments:
            local:
              - domain: api.example.com
                subdomain: bad.label
    "# });
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(errors.iter().all(|error| error.contains("golem.yaml")));
    assert!(
        errors
            .iter()
            .any(|error| error.contains("cannot define both domain and subdomain"))
    );
    assert!(
        errors
            .iter()
            .any(|error| error.contains("Invalid deployment subdomain bad.label"))
    );
}

#[test]
fn deployment_entries_require_exactly_one_domain_field() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        httpApi:
          deployments:
            local:
              - domain: api.example.com
                subdomain: hello-api
              - agents: {}
    "# };

    let tmp_dir = tempfile::tempdir().unwrap();
    let golem_yaml_path = tmp_dir.path().join("golem.yaml");
    fs::write(&golem_yaml_path, source).unwrap();
    let raw_apps = vec![
        app_raw::ApplicationWithSource::from_yaml_file(&golem_yaml_path)
            .expect("raw manifest should parse"),
    ];

    let (app_name_and_envs, warns, errors) =
        Application::preload_from_raw_apps(&raw_apps).into_product();
    assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
    assert!(errors.is_empty(), "\n{}", errors.join("\n\n"));
    let Some(ApplicationPreload {
        application_name,
        environments,
        local_server,
        version: _,
    }) = app_name_and_envs
    else {
        panic!("expected Some(ApplicationPreload)")
    };

    let (_app, warns, errors) = Application::from_raw_apps(
        std::env::current_dir().unwrap(),
        application_name,
        environments,
        local_server,
        selector("local", &[]),
        raw_apps,
    )
    .into_product();

    assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
    assert_eq!(errors.len(), 2, "\n{}", errors.join("\n\n"));
    assert!(
        errors
            .iter()
            .any(|error| error.contains("cannot define both"))
    );
    assert!(
        errors
            .iter()
            .any(|error| error.contains("must define either"))
    );
}

fn assert_preload_rejects_duplicate_sources(declaration: &str, entity: &str) {
    for included_name in ["a.yaml", "z.yaml"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("golem.yaml");
        let included = dir.path().join(included_name);
        fs::write(
            &root,
            "app: primary\nenvironments:\n  local:\n    server: local\n",
        )
        .unwrap();
        fs::write(&included, declaration).unwrap();
        let sources = BTreeSet::from([root.clone(), included.clone()]);
        let raw_apps = sources
            .iter()
            .map(|source| app_raw::ApplicationWithSource::from_yaml_file(source).unwrap())
            .collect::<Vec<_>>();
        let (preload, warnings, errors) =
            Application::preload_from_raw_apps(&raw_apps).into_product();
        assert!(preload.is_none(), "Duplicate {entity} was accepted");
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(errors.len(), 1, "{errors:?}");
        for expected in [
            entity,
            "multiple sources",
            root.to_str().unwrap(),
            included.to_str().unwrap(),
        ] {
            assert!(errors[0].contains(expected), "{errors:?}");
        }
    }
}

#[test]
fn preload_rejects_duplicate_app_sources_in_either_filename_order() {
    assert_preload_rejects_duplicate_sources("app: shadow\n", "app");
}

#[test]
fn preload_rejects_duplicate_environment_sources_in_either_filename_order() {
    assert_preload_rejects_duplicate_sources(
        "environments:\n  local:\n    server: cloud\n",
        "Environment",
    );
}

#[test]
fn preload_merges_distinct_environment_sources_in_either_filename_order() {
    for included_name in ["a.yaml", "z.yaml"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("golem.yaml");
        let included = dir.path().join(included_name);
        fs::write(
            &root,
            "app: primary\nenvironments:\n  local:\n    server: local\n",
        )
        .unwrap();
        fs::write(&included, "environments:\n  remote:\n    server: cloud\n").unwrap();
        let raw_apps = BTreeSet::from([root, included])
            .iter()
            .map(|source| app_raw::ApplicationWithSource::from_yaml_file(source).unwrap())
            .collect::<Vec<_>>();
        let (preload, warnings, errors) =
            Application::preload_from_raw_apps(&raw_apps).into_product();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(errors.is_empty(), "{errors:?}");
        let preload = preload.unwrap();
        assert_eq!(preload.application_name.value.0, "primary");
        assert_eq!(
            preload
                .environments
                .keys()
                .map(|name| name.0.as_str())
                .collect::<Vec<_>>(),
            ["local", "remote"]
        );
    }
}

#[test]
fn local_server_is_singleton_across_manifest_sources() {
    let tmp_dir = tempfile::tempdir().unwrap();
    let root = tmp_dir.path().join("golem.yaml");
    let included = tmp_dir.path().join("included.yaml");

    fs::write(
        &root,
        indoc! {r#"
            app: test-app
            localServer:
              routerPort: 9882
            environments:
              local:
                server: local
        "#},
    )
    .unwrap();
    fs::write(
        &included,
        indoc! {r#"
            localServer:
              routerPort: 9883
        "#},
    )
    .unwrap();

    let raw_apps = vec![
        app_raw::ApplicationWithSource::from_yaml_file(&root).unwrap(),
        app_raw::ApplicationWithSource::from_yaml_file(&included).unwrap(),
    ];

    let (_app_name_and_envs, warns, errors) =
        Application::preload_from_raw_apps(&raw_apps).into_product();

    assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
    assert_eq!(errors.len(), 1);
    assert!(
        errors[0].contains("localServer"),
        "unexpected error: {}",
        errors[0]
    );
}

#[test]
fn includes_loader_is_lenient_to_unknown_top_level_fields() {
    let tmp_dir = tempfile::tempdir().unwrap();
    let golem_yaml_path = tmp_dir.path().join("golem.yaml");

    fs::write(
        &golem_yaml_path,
        indoc! {r#"
            manifestVersion: 2.0.0
            includes:
              - ./shared/*.yaml
            futureMigrationHints:
              message: planned
        "#},
    )
    .unwrap();

    assert_eq!(
        includes_from_yaml_file(&golem_yaml_path),
        vec!["./shared/*.yaml".to_string()]
    );
}
