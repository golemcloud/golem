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

use super::{load_app_errors, load_app_for_env, with_resolved_agent};
use crate::model::app::{
    Application, ToolName, selected_default_tools, unknown_default_tool_names,
};
use crate::model::app_raw;
use crate::model::cascade::property::Property;
use golem_common::model::component::ComponentName;
use golem_common::model::tool::ToolFilesystemAccess;
use indoc::indoc;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::collections::BTreeSet;
use test_r::test;

fn default_bash_release() -> app_raw::RegistrySubject {
    app_raw::RegistrySubject::ByCoordinates(app_raw::RegistrySubjectByCoordinates {
        account: "builtin-tool-owner@golem.cloud".to_string(),
        name: "bash".to_string(),
        version: golem_common::model::tool::BUILTIN_BASH_TOOL_VERSION.to_string(),
    })
}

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
        .into_iter()
        .map(|(name, binding)| (name, binding.filesystem_access))
        .collect()
}

#[test]
fn default_tools_get_an_environment_binding_with_file_access() {
    let source = indoc! {r#"
        app: plain-app
        environments:
          local:
            server: local
    "#};
    let (app, _dir) = load_app_for_env(source, "local", &[]);

    assert_eq!(
        environment_filesystem_access(&app, &[]),
        [("bash".to_string(), ToolFilesystemAccess::Allowed)]
    );
}

#[test]
fn a_manifest_environment_binding_merges_over_the_default_tool_binding() {
    let source = indoc! {r#"
        app: plain-app
        environments:
          local:
            server: local
            tools:
              bash: {}
          restricted:
            server: local
            tools:
              bash:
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
fn a_default_tool_that_a_native_tool_replaces_gets_no_environment_binding_of_its_own() {
    let source = indoc! {r#"
        app: plain-app
        environments:
          local:
            server: local
          explicit:
            server: local
            tools:
              bash:
                secretKeysReadable: []
    "#};

    let (app, _dir) = load_app_for_env(source, "local", &[]);
    assert_eq!(environment_filesystem_access(&app, &["bash"]), []);

    // The binding that the manifest gives stays readable: the deployment gives it to the
    // agent types, because the server keeps its own environment binding for a native tool.
    let (app, _dir) = load_app_for_env(source, "explicit", &[]);
    assert_eq!(environment_filesystem_access(&app, &["bash"]), []);
    let manifest_binding = &app.environment_tool_bindings()["bash"];
    assert!(!manifest_binding.secret_keys_readable.is_empty());
    let (app, _dir) = load_app_for_env(source, "local", &[]);
    assert!(app.environment_tool_bindings().is_empty());
}

#[test]
fn an_agent_binding_of_a_default_tool_needs_no_declaration() {
    let source = indoc! {r#"
        app: plain-app
        environments:
          local:
            server: local
        components:
          app:main:
            componentWasm: main.wasm
        agents:
          Shell:
            tools:
              bash:
                filesystemAccess: denied
    "#};
    let (app, _dir) = load_app_for_env(source, "local", &[]);

    assert_eq!(
        deployed_releases(&app),
        [("bash".to_string(), default_bash_release())]
    );
    assert_eq!(
        environment_filesystem_access(&app, &[]),
        [("bash".to_string(), ToolFilesystemAccess::Allowed)]
    );
    with_resolved_agent(&app, "app:main", "Shell", |agent| {
        assert_eq!(
            agent.tool_bindings()["bash"].filesystem_access,
            ToolFilesystemAccess::Denied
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
    assert!(app.environment_tool_bindings().is_empty());
}

#[test]
fn a_deployment_declares_the_default_tools_that_the_environment_can_use() {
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

    assert_eq!(deployed_tool_names(&app, &[]), ["bash", "search"]);
    assert_eq!(deployed_tool_names(&app, &["bash"]), ["search"]);
    assert_eq!(deployed_tool_names(&app, &["search"]), ["bash", "search"]);
    assert!(
        app.resolve_remote_tool_provision(&ToolName::try_from("bash").unwrap())
            .is_ok()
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
fn default_tools_inherit_the_config_keys_and_secrets_of_the_agent() {
    let source = indoc! {r#"
        app: plain-app
        environments:
          local:
            server: local
    "#};

    // A binding without a scope reads what its agent reads.
    let (app, _dir) = load_app_for_env(source, "local", &[]);
    let bash = &app.deployed_environment_tool_bindings(&BTreeSet::new())["bash"];
    assert!(bash.config_keys_readable.is_empty());
    assert!(bash.secret_keys_readable.is_empty());
    assert!(bash.secret_keys_revealable.is_empty());
}

#[test]
fn a_manifest_binding_limits_the_keys_of_a_default_tool_to_none_or_to_some() {
    let source = indoc! {r#"
        app: plain-app
        environments:
          none:
            server: local
            tools:
              bash:
                configKeysReadable: []
                secretKeysReadable: []
                secretKeysRevealable: []
          some:
            server: local
            tools:
              bash:
                secretKeysReadable:
                  - credentials.github.token
    "#};
    let no_config_keys = app_raw::ManifestConfigKeyScope::Keys(vec![]);
    let no_secrets = app_raw::ManifestSecretKeyScope::Keys(vec![]);

    let (app, _dir) = load_app_for_env(source, "none", &[]);
    let bash = &app.deployed_environment_tool_bindings(&BTreeSet::new())["bash"];
    assert_eq!(bash.config_keys_readable, [no_config_keys]);
    assert_eq!(bash.secret_keys_readable, std::slice::from_ref(&no_secrets));
    assert_eq!(
        bash.secret_keys_revealable,
        std::slice::from_ref(&no_secrets)
    );

    // A scope that the manifest does not write stays without a limit.
    let (app, _dir) = load_app_for_env(source, "some", &[]);
    let bash = &app.deployed_environment_tool_bindings(&BTreeSet::new())["bash"];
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
fn default_tools_are_added_when_the_manifest_declares_no_tools() {
    let source = indoc! {r#"
        app: plain-app
        environments:
          local:
            server: local
    "#};
    let (app, _dir) = load_app_for_env(source, "local", &[]);

    assert_eq!(
        deployed_releases(&app),
        [("bash".to_string(), default_bash_release())]
    );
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
              bash:
                filesystemAccess: denied
    "#};

    let (app, _dir) = load_app_for_env(source, "local", &[]);
    assert_eq!(deployed_releases(&app), []);
    assert_eq!(environment_filesystem_access(&app, &[]), []);

    for environment in ["staging", "listed", "restricted"] {
        let (app, _dir) = load_app_for_env(source, environment, &[]);
        assert_eq!(
            deployed_releases(&app),
            [("bash".to_string(), default_bash_release())],
            "{environment}"
        );
    }

    // The selection and the binding of a default tool are in one block. The selection is
    // not a binding.
    let (app, _dir) = load_app_for_env(source, "restricted", &[]);
    assert_eq!(
        environment_filesystem_access(&app, &[]),
        [("bash".to_string(), ToolFilesystemAccess::Denied)]
    );
    let (app, _dir) = load_app_for_env(source, "listed", &[]);
    assert_eq!(
        environment_filesystem_access(&app, &[]),
        [("bash".to_string(), ToolFilesystemAccess::Allowed)]
    );
    assert!(app.environment_tool_bindings().is_empty());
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
    assert_eq!(environment_filesystem_access(&app, &[]), []);
}

#[test]
fn component_tool_defaults_are_preserved_and_overridden_per_agent() {
    let source = indoc! { r#"
        app: hello-app
        environments:
          local:
            server: local
            componentPresets: narrowed
        componentTemplates:
          defaults:
            tools:
              search:
                parameters: { root: /template, depth: 2 }
                secretKeysReadable: [shared, template]
            presets:
              narrowed:
                tools:
                  search:
                    parameters: { root: /component }
                    secretKeysReadable: [shared, preset]
        components:
          app:main:
            templates: defaults
            componentWasm: dummy-component.wasm
            tools:
              extra: {}
        agents:
          first:
            tools:
              search:
                parameters: { depth: 1 }
                secretKeysReadable: [shared, agent]
          second:
            toolsMergeMode: replace
            tools:
              extra:
                parameters: { own: true }
    "# };

    let (app, _app_tmp_dir) = load_app_for_env(source, "local", &["narrowed"]);
    let component_name = ComponentName("app:main".to_string());
    let component = app.component(&component_name);
    let baseline = component.layer_properties().tool_bindings.value();
    assert_eq!(baseline["search"].parameters["root"], json!("/component"));
    assert_eq!(baseline["search"].parameters["depth"], json!(2));
    assert_eq!(baseline["search"].secret_keys_readable.len(), 2);
    assert!(baseline.contains_key("extra"));

    with_resolved_agent(&app, "app:main", "first", |agent| {
        let bindings = agent.tool_bindings();
        assert_eq!(bindings["search"].parameters["root"], json!("/component"));
        assert_eq!(bindings["search"].parameters["depth"], json!(1));
        assert_eq!(bindings["search"].secret_keys_readable.len(), 3);
        assert!(bindings.contains_key("extra"));
    });
    with_resolved_agent(&app, "app:main", "second", |agent| {
        let bindings = agent.tool_bindings();
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings["extra"].parameters["own"], json!(true));
    });
}

#[test]
fn agent_templates_apply_tool_operations_to_component_defaults() {
    let source = indoc! { r#"
        app: hello-app
        environments:
          local:
            server: local
        componentTemplates:
          remove-default:
            toolsMergeMode: remove
            tools:
              search: {}
          clear-defaults:
            toolsMergeMode: replace
          narrow:
            tools:
              search:
                parameters: { depth: 7 }
                secretKeysReadable: [shared, template]
        components:
          app:main:
            componentWasm: dummy-component.wasm
            tools:
              search:
                parameters: { root: /component, depth: 2 }
                secretKeysReadable: [shared, component]
              other: {}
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
        assert_eq!(binding.parameters["root"], json!("/component"));
        assert_eq!(binding.parameters["depth"], json!(7));
        assert_eq!(binding.secret_keys_readable.len(), 2);
        assert!(agent.tool_bindings().contains_key("other"));
    });
}
