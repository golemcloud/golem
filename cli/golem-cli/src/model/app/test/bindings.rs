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

use super::{load_app_errors, load_app_for_env, parse_component_name, with_resolved_agent};
use crate::model::app::{
    Application, ToolName, selected_default_tools, unknown_default_tool_names,
};
use crate::model::app_raw;
use crate::model::cascade::property::Property;
use golem_common::model::component::ComponentName;
use golem_common::model::tool::ToolFilesystemAccess;
use indexmap::IndexMap;
use indoc::indoc;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::collections::BTreeSet;
use test_r::test;

fn deployed_releases(app: &Application) -> Vec<(String, app_raw::RegistrySubject)> {
    app.deployed_remote_release_references()
        .map(|(name, release)| (name.to_string(), release.clone()))
        .collect()
}

fn deployed_tool_names(app: &Application, native_default_tools: &[&str]) -> Vec<String> {
    let native_default_tools = native_default_tools
        .iter()
        .map(|name| ToolName::try_from(*name).unwrap())
        .collect();
    app.deployed_tool_declarations(&native_default_tools)
        .keys()
        .map(ToString::to_string)
        .collect()
}

fn environment_filesystem_access(
    app: &Application,
    native_default_tools: &[&str],
) -> Vec<(String, ToolFilesystemAccess)> {
    let native_default_tools = native_default_tools
        .iter()
        .map(|name| ToolName::try_from(*name).unwrap())
        .collect();
    app.deployed_environment_tool_bindings(&native_default_tools)
        .unwrap()
        .into_iter()
        .map(|(name, binding)| (name, binding.filesystem_access))
        .collect()
}

#[test]
fn default_tools_do_not_synthesize_environment_bindings() {
    let source = indoc! {r#"
        app: plain-app
        environments:
          local:
            server: local
    "#};
    let (app, _dir) = load_app_for_env(source, "local", &[]);

    assert!(environment_filesystem_access(&app, &[]).is_empty());
}

#[test]
fn declaration_presets_own_tool_policy() {
    let source = indoc! {r#"
        app: plain-app
        environments:
          local:
            server: local
          restricted:
            server: local
        tools:
          bash:
            filesystemAccess: allowed
            presets:
              app-env:restricted:
                filesystemAccess: denied
    "#};

    let (app, _dir) = load_app_for_env(source, "local", &[]);
    assert_eq!(
        environment_filesystem_access(&app, &[]),
        [("bash".to_string(), ToolFilesystemAccess::Allowed)]
    );

    let (app, _dir) = load_app_for_env(source, "restricted", &[]);
    assert_eq!(
        environment_filesystem_access(&app, &[]),
        [("bash".to_string(), ToolFilesystemAccess::Denied)]
    );
}

#[test]
fn a_native_default_does_not_replace_explicit_declaration_policy() {
    let source = indoc! {r#"
        app: plain-app
        environments:
          local:
            server: local
          explicit:
            server: local
        tools:
          bash:
            presets:
              app-env:explicit:
                secretKeysReadable: []
    "#};

    let (app, _dir) = load_app_for_env(source, "local", &[]);
    assert_eq!(
        environment_filesystem_access(&app, &["bash"]),
        [("bash".into(), ToolFilesystemAccess::Unset)]
    );

    let (app, _dir) = load_app_for_env(source, "explicit", &[]);
    assert_eq!(
        environment_filesystem_access(&app, &["bash"]),
        [("bash".into(), ToolFilesystemAccess::Unset)]
    );
    let bindings = app.environment_tool_bindings().unwrap();
    let manifest_binding = &bindings["bash"];
    assert!(!manifest_binding.secret_keys_readable.is_empty());
    let (app, _dir) = load_app_for_env(source, "local", &[]);
    assert!(
        app.environment_tool_bindings().unwrap()["bash"]
            .secret_keys_readable
            .is_empty()
    );
}

#[test]
fn caller_lists_do_not_own_declaration_policy() {
    let source = indoc! {r#"
        app: plain-app
        environments:
          local:
            server: local
        components:
          app:main:
            componentWasm: main.wasm
        tools:
          bash:
            filesystemAccess: allowed
        agents:
          Shell:
            tools: [bash]
    "#};
    let (app, _dir) = load_app_for_env(source, "local", &[]);

    assert!(deployed_releases(&app).is_empty());
    assert_eq!(
        environment_filesystem_access(&app, &[]),
        [("bash".to_string(), ToolFilesystemAccess::Allowed)]
    );
    with_resolved_agent(&app, "app:main", "Shell", |agent| {
        assert_eq!(
            agent.tool_bindings()["bash"].filesystem_access,
            ToolFilesystemAccess::Unset
        );
    });
}

#[test]
fn default_tools_take_no_part_in_a_build() {
    let source = indoc! {r#"
        app: plain-app
        environments:
          local:
            server: local
        bridge:
          rust:
            internal:
              tools: "*"
    "#};
    let (app, _dir) = load_app_for_env(source, "local", &[]);

    assert_eq!(app.remote_release_references().count(), 0);
    assert!(!app.known_application_tool_names().contains("bash"));
    assert!(!app.requires_remote_release_bridge_metadata());
    assert!(app.environment_tool_bindings().unwrap().is_empty());
}

#[test]
fn a_deployment_registers_only_explicit_declarations() {
    let source = indoc! {r#"
        app: plain-app
        environments:
          local:
            server: local
        tools:
          search:
            release:
              account: publisher@example.com
              name: search
              version: 1.0.0
    "#};
    let (app, _dir) = load_app_for_env(source, "local", &[]);

    assert_eq!(deployed_tool_names(&app, &[]), ["search"]);
    assert_eq!(deployed_tool_names(&app, &["bash"]), ["search"]);
    assert_eq!(deployed_tool_names(&app, &["search"]), ["search"]);
    assert!(
        app.resolve_remote_tool_provision(&ToolName::try_from("bash").unwrap())
            .is_err()
    );
}

#[test]
fn a_native_tool_of_the_server_takes_the_place_of_a_default_tool() {
    let source = indoc! {r#"
        app: plain-app
        environments:
          local:
            server: local
          none:
            server: local
            tools:
              defaults: []
    "#};
    let bash = ToolName::try_from("bash").unwrap();
    let native = BTreeSet::from([bash.clone(), ToolName::try_from("native-search").unwrap()]);

    let (app, _dir) = load_app_for_env(source, "local", &[]);
    assert_eq!(
        app.default_tools_with_a_native_tool(&native),
        BTreeSet::from([bash])
    );
    assert!(
        app.default_tools_with_a_native_tool(&BTreeSet::new())
            .is_empty()
    );

    // A default tool that the environment does not select is not there to be replaced.
    let (app, _dir) = load_app_for_env(source, "none", &[]);
    assert!(app.default_tools_with_a_native_tool(&native).is_empty());
}

#[test]
fn an_unrestricted_declaration_preserves_omitted_key_scopes() {
    let source = indoc! {r#"
        app: plain-app
        environments:
          local:
            server: local
        tools:
          bash: {}
    "#};

    // A binding without a scope reads what its agent reads.
    let (app, _dir) = load_app_for_env(source, "local", &[]);
    let bindings = app
        .deployed_environment_tool_bindings(&BTreeSet::new())
        .unwrap();
    let bash = &bindings["bash"];
    assert!(bash.config_keys_readable.is_empty());
    assert!(bash.secret_keys_readable.is_empty());
    assert!(bash.secret_keys_revealable.is_empty());
}

#[test]
fn declaration_environment_presets_limit_key_scopes() {
    let source = indoc! {r#"
        app: plain-app
        environments:
          none:
            server: local
          some:
            server: local
        tools:
          bash:
            presets:
              app-env:none:
                configKeysReadable: []
                secretKeysReadable: []
                secretKeysRevealable: []
              app-env:some:
                secretKeysReadable:
                  - credentials.github.token
    "#};
    let no_config_keys = app_raw::ManifestConfigKeyScope::Keys(vec![]);
    let no_secrets = app_raw::ManifestSecretKeyScope::Keys(vec![]);

    let (app, _dir) = load_app_for_env(source, "none", &[]);
    let bindings = app
        .deployed_environment_tool_bindings(&BTreeSet::new())
        .unwrap();
    let bash = &bindings["bash"];
    assert_eq!(bash.config_keys_readable, [no_config_keys]);
    assert_eq!(bash.secret_keys_readable, std::slice::from_ref(&no_secrets));
    assert_eq!(
        bash.secret_keys_revealable,
        std::slice::from_ref(&no_secrets)
    );

    // A scope that the manifest does not write stays without a limit.
    let (app, _dir) = load_app_for_env(source, "some", &[]);
    let bindings = app
        .deployed_environment_tool_bindings(&BTreeSet::new())
        .unwrap();
    let bash = &bindings["bash"];
    assert!(bash.config_keys_readable.is_empty());
    assert_eq!(
        bash.secret_keys_readable,
        [app_raw::ManifestSecretKeyScope::Keys(vec![
            "credentials.github.token".to_string()
        ])]
    );
    assert!(bash.secret_keys_revealable.is_empty());
}

#[test]
fn default_names_do_not_imply_releases() {
    let source = indoc! {r#"
        app: plain-app
        environments:
          local:
            server: local
    "#};
    let (app, _dir) = load_app_for_env(source, "local", &[]);

    assert!(deployed_releases(&app).is_empty());
}

#[test]
fn default_tools_are_selected_per_environment() {
    let source = indoc! {r#"
        app: plain-app
        environments:
          local:
            server: local
            tools:
              defaults: []
          staging:
            server: local
            tools:
              defaults: "*"
          listed:
            server: local
            tools:
              defaults: [bash]
          restricted:
            server: local
            tools:
              defaults: [bash]
    "#};

    let (app, _dir) = load_app_for_env(source, "local", &[]);
    assert_eq!(deployed_releases(&app), []);
    assert_eq!(environment_filesystem_access(&app, &[]), []);

    for environment in ["staging", "listed", "restricted"] {
        let (app, _dir) = load_app_for_env(source, environment, &[]);
        assert!(deployed_releases(&app).is_empty(), "{environment}");
    }

    let (app, _dir) = load_app_for_env(source, "restricted", &[]);
    assert!(environment_filesystem_access(&app, &[]).is_empty());
    let (app, _dir) = load_app_for_env(source, "listed", &[]);
    assert!(environment_filesystem_access(&app, &[]).is_empty());
    assert!(app.environment_tool_bindings().unwrap().is_empty());
}

#[test]
fn an_environment_selects_all_none_or_some_of_the_default_tools() {
    let tool = |name| golem_common::model::tool::DefaultTool {
        name,
        version: "1.0.0",
        filesystem_access: ToolFilesystemAccess::Allowed,
    };
    let default_tools = [tool("bash"), tool("git")];
    let list = |names: &[&str]| {
        Some(app_raw::ManifestDefaultTools::Names(
            names.iter().map(|name| name.to_string()).collect(),
        ))
    };
    let selected = |selection: Option<app_raw::ManifestDefaultTools>| {
        selected_default_tools(selection.as_ref(), &default_tools)
            .into_iter()
            .map(|tool| tool.name)
            .collect::<Vec<_>>()
    };

    assert_eq!(selected(None), ["bash", "git"]);
    assert_eq!(
        selected(Some(app_raw::ManifestDefaultTools::All("*".to_string()))),
        ["bash", "git"]
    );
    assert_eq!(selected(list(&[])), Vec::<&str>::new());
    assert_eq!(selected(list(&["bash"])), ["bash"]);
    assert_eq!(selected(list(&["git", "bash"])), ["bash", "git"]);

    assert_eq!(
        unknown_default_tool_names(list(&["git", "grep"]).as_ref(), &default_tools),
        ["grep"]
    );
    assert!(unknown_default_tool_names(None, &default_tools).is_empty());
}

#[test]
fn a_name_that_is_not_a_default_tool_is_a_manifest_error() {
    let errors = load_app_errors(indoc! {r#"
        app: plain-app
        environments:
          local:
            server: local
          staging:
            server: local
            tools:
              defaults: [bash, grep]
    "#});

    assert!(
        errors
            .iter()
            .any(|error| error.contains("Environment staging selects 'grep' in tools.defaults")),
        "{errors:?}"
    );
    assert!(
        !errors.iter().any(|error| error.contains("'bash'")),
        "{errors:?}"
    );
}

#[test]
fn a_manifest_declaration_replaces_the_default_tool_of_the_same_name() {
    let source = indoc! {r#"
        app: own-bash
        environments:
          local:
            server: local
        tools:
          bash:
            release:
              account: publisher@example.com
              name: bash
              version: 9.9.9
    "#};
    let (app, _dir) = load_app_for_env(source, "local", &[]);

    assert_eq!(
        deployed_releases(&app),
        [(
            "bash".to_string(),
            app_raw::RegistrySubject::ByCoordinates(app_raw::RegistrySubjectByCoordinates {
                account: "publisher@example.com".to_string(),
                name: "bash".to_string(),
                version: "9.9.9".to_string(),
            })
        )]
    );
    assert_eq!(
        environment_filesystem_access(&app, &[]),
        [("bash".to_string(), ToolFilesystemAccess::Unset)]
    );
}

#[test]
fn component_tool_lists_are_replaced_per_agent_without_policy() {
    let source = indoc! { r#"
        app: hello-app
        environments:
          local:
            server: local
            componentPresets: narrowed
        componentTemplates:
          defaults:
            tools: [search]
            presets:
              narrowed:
                tools: [search, extra]
        components:
          app:main:
            templates: defaults
            componentWasm: dummy-component.wasm
            tools: [extra]
        agents:
          first:
            tools: [search]
          second:
            tools: []
    "# };

    let (app, _app_tmp_dir) = load_app_for_env(source, "local", &["narrowed"]);
    let component_name = ComponentName("app:main".to_string());
    let component = app.component(&component_name);
    let baseline = component.layer_properties().tool_bindings.value();
    assert_eq!(baseline.len(), 1);
    assert!(baseline.contains_key("extra"));

    with_resolved_agent(&app, "app:main", "first", |agent| {
        let bindings = agent.tool_bindings();
        assert_eq!(bindings.len(), 1);
        assert!(bindings["search"].parameters.is_empty());
        assert!(bindings["search"].secret_keys_readable.is_empty());
    });
    with_resolved_agent(&app, "app:main", "second", |agent| {
        assert!(agent.tool_bindings().is_empty());
    });
}

#[test]
fn initial_tool_defaults_are_inherited_only_until_a_list_replaces_them() {
    for (environment_tools, component_tools, expected_component) in [
        ("", "", vec!["bash"]),
        ("tools: { defaults: [] }", "", vec![]),
        ("tools: { defaults: [] }", "tools: [bash]", vec!["bash"]),
        ("tools: { defaults: [bash] }", "tools: []", vec![]),
        ("", "tools: [search]", vec!["search"]),
    ] {
        let source = format!(
            "app: defaults-app\nenvironments:\n  local:\n    server: local\n    {environment_tools}\ncomponents:\n  app:main:\n    componentWasm: main.wasm\n    {component_tools}\nagents:\n  inherited: {{}}\n  empty:\n    tools: []\n  selected:\n    tools: [search]\n"
        );
        let (app, _dir) = load_app_for_env(&source, "local", &[]);
        let component_name = parse_component_name("app:main");
        assert_eq!(
            app.component(&component_name)
                .layer_properties()
                .tool_bindings
                .value()
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            expected_component,
        );
        with_resolved_agent(&app, "app:main", "inherited", |agent| {
            assert_eq!(
                agent
                    .tool_bindings()
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                expected_component
            );
        });
        with_resolved_agent(&app, "app:main", "empty", |agent| {
            assert!(agent.tool_bindings().is_empty())
        });
        with_resolved_agent(&app, "app:main", "selected", |agent| {
            assert_eq!(
                agent
                    .tool_bindings()
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                vec!["search"]
            );
        });
        assert!(app.tool_declarations().is_empty());
        assert_eq!(app.default_tool_release_references().count(), 0);
    }
}

#[test]
fn declaration_policy_and_initial_card_follow_environment_and_custom_presets() {
    let source = indoc! {r#"
        app: declaration-app
        environments:
          local:
            server: local
        components:
          app:main:
            componentWasm: main.wasm
            config: { component: true }
        tools:
          search:
            component: app:main
            tool: guest-search
            parameters: { root: /base, depth: 1 }
            config: { declaration: true }
            initialCard:
              lowerBound:
                positive: ["env(?agent) @ ?agent : read : BASE"]
            presets:
              app-env:local:
                parameters: { depth: 2 }
                config: { environment: true }
              narrowed:
                parametersMergeMode: replace
                parameters: { selected: true }
                config: { custom: true }
                initialCard:
                  lowerBound:
                    positive: ["env(?agent) @ ?agent : read : CUSTOM"]
    "#};
    let (app, _dir) = load_app_for_env(source, "local", &["narrowed"]);
    let name = ToolName::try_from("search").unwrap();
    let binding = app.resolve_tool_binding(&name).unwrap();
    assert_eq!(
        binding.parameters,
        IndexMap::<String, serde_json::Value>::from_iter([("selected".into(), json!(true))])
    );
    let provision = app
        .resolve_tool_provision(&name, &parse_component_name("app:main"))
        .unwrap();
    assert_eq!(
        provision.properties.config,
        Some(json!({"component": true, "declaration": true, "environment": true, "custom": true}))
    );
    assert_eq!(
        provision
            .properties
            .initial_card
            .as_ref()
            .unwrap()
            .lower_bound
            .positive,
        vec!["env(?agent) @ ?agent : read : CUSTOM"]
    );
    let implicit = ToolName::try_from("implicit").unwrap();
    assert!(
        app.resolve_tool_binding(&implicit)
            .unwrap()
            .parameters
            .is_empty()
    );
    assert_eq!(
        app.resolve_tool_provision(&implicit, &parse_component_name("app:main"))
            .unwrap()
            .properties
            .config,
        None
    );
    assert!(app.resolve_remote_tool_provision(&implicit).is_err());
}

#[test]
fn tool_declaration_materializes_inherited_and_replacement_initial_cards() {
    let source = indoc! {r#"
        app: declaration-app
        environments:
          local:
            server: local
        components:
          app:provider:
            componentWasm: provider.wasm
            initialCard:
              lowerBound:
                positive: ["network() @ * : connect : inherited.example.com:443"]
        tools:
          inherited:
            component: app:provider
          empty:
            component: app:provider
            initialCard: {}
          replaced:
            component: app:provider
            initialCard:
              lowerBound:
                positive: ["network() @ * : connect : replacement.example.com:443"]
    "#};
    let (app, _dir) = load_app_for_env(source, "local", &[]);
    for (name, expected) in [
        ("inherited", Some("inherited.example.com")),
        ("empty", None),
        ("replaced", Some("replacement.example.com")),
    ] {
        let name = ToolName::try_from(name).unwrap();
        let provision = app
            .resolve_tool_provision(&name, &parse_component_name("app:provider"))
            .unwrap();
        let permissions = crate::model::component::tool_initial_permission_from_manifest_card(
            provision.properties.initial_card.as_ref(),
            &golem_common::model::card::ToolPermissionMonomorphizationContext {
                account: "consumer@example.com".into(),
                application: golem_common::model::application::ApplicationName("consumer".into()),
                environment: golem_common::model::environment::EnvironmentName("local".into()),
                tool_name: name,
            },
        )
        .unwrap();
        let grants = &permissions.lower_bound.positive;
        match expected {
            Some(host) => {
                assert_eq!(grants.len(), 1);
                assert!(grants[0].render().unwrap().contains(host));
            }
            None => assert!(grants.is_empty()),
        }
    }
}

#[test]
fn agent_template_lists_replace_component_lists_including_empty() {
    let source = indoc! { r#"
        app: hello-app
        environments:
          local:
            server: local
        componentTemplates:
          remove-default:
            tools: [other]
          clear-defaults:
            tools: []
          narrow:
            tools: [search]
        components:
          app:main:
            componentWasm: dummy-component.wasm
            tools: [search, other]
        agents:
          removing:
            templates: remove-default
          clearing:
            templates: clear-defaults
          narrowing:
            templates: narrow
    "# };
    let (app, _app_tmp_dir) = load_app_for_env(source, "local", &[]);
    with_resolved_agent(&app, "app:main", "removing", |agent| {
        assert!(!agent.tool_bindings().contains_key("search"));
        assert!(agent.tool_bindings().contains_key("other"));
    });
    with_resolved_agent(&app, "app:main", "clearing", |agent| {
        assert!(agent.tool_bindings().is_empty());
    });
    with_resolved_agent(&app, "app:main", "narrowing", |agent| {
        let binding = &agent.tool_bindings()["search"];
        assert!(binding.parameters.is_empty());
        assert!(binding.secret_keys_readable.is_empty());
        assert!(!agent.tool_bindings().contains_key("other"));
    });
}
