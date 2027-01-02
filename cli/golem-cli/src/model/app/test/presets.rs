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
    agent_applied_layers_trace, component_applied_layers_trace, load_app_errors,
    load_app_errors_with_selector, load_app_for_env, parse_component_name, selector,
    with_resolved_agent,
};
use crate::model::app::ToolName;
use indoc::indoc;
use pretty_assertions::assert_eq;
use serde_json::json;
use test_r::test;

#[test]
fn fast_component_presets_inherit_without_spreading_to_other_selections() {
    let source = indoc! { r#"
        app: fast-presets
        environments:
          local:
            server: local
        componentTemplates:
          base:
            componentWasm: component.wasm
            presets:
              custom-dev:
                fast: true
              quick: {}
        components:
          app:main:
            templates: base
            presets:
              custom-dev:
                env:
                  MODE: extended
              quick: {}
              another:
                fast: true
    "# };
    for (selected, expected) in [
        (vec!["custom-dev"], vec!["custom-dev"]),
        (vec!["quick"], vec![]),
        (vec!["quick", "another"], vec!["another"]),
    ] {
        let (app, _dir) = load_app_for_env(source, "local", &selected);
        let name = parse_component_name("app:main");
        assert_eq!(
            app.component(&name)
                .fast_presets()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            expected
        );
    }
}

#[test]
fn component_presets_use_last_custom_default_or_selector_order() {
    let source = indoc! { r#"
        app: hello-app
        environments:
          local:
            server: local
        components:
          app:main:
            presets:
              first:
                default: true
                componentWasm: first.wasm
              second:
                default: true
                componentWasm: second.wasm
              third:
                componentWasm: third.wasm
              app-env:local:
                default: true
                componentWasm: environment.wasm
    "# };
    for (selected, expected) in [
        (&[][..], "second.wasm"),
        (&["third", "first"][..], "first.wasm"),
    ] {
        let (app, dir) = load_app_for_env(source, "local", selected);
        let name = parse_component_name("app:main");
        assert_eq!(app.component(&name).wasm(), dir.path().join(expected));
    }
}

#[test]
fn test_layer_non_matching_defaults() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local
            componentPresets: debug
          cloud:
            server: cloud
            componentPresets: release

        componentTemplates:
          malbogle:
            componentWasm: dummy-component.wasm

        components:
          # Defines debug/release so they are known preset names; app:main
          # below deliberately does not define them, to exercise the fallback.
          app:other:
            componentWasm: other.wasm
            presets:
              debug:
                componentWasm: other-debug.wasm
              release:
                componentWasm: other-release.wasm
          app:main:
            templates: malbogle
            presets:
              a:
                componentWasm: a.wasm
              b:
                componentWasm: b.wasm

    "# };

    let (app, app_tmp_dir) = load_app_for_env(source, "local", &["debug"]);

    let component_name = parse_component_name("app:main");
    let component = app.component(&component_name);

    assert_eq!(component.wasm(), app_tmp_dir.path().join("a.wasm"));
}

#[test]
fn test_component_resolution_order_is_common_env_custom() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local
            componentPresets: debug

        components:
          app:main:
            componentWasm: common.wasm
            env:
              KEY: common
              COMMON_ONLY: common
            presets:
              app-env:local:
                componentWasm: env.wasm
                env:
                  KEY: env
                  ENV_ONLY: env
              debug:
                componentWasm: custom.wasm
                env:
                  KEY: custom
                  CUSTOM_ONLY: custom
    "# };

    let (app, app_tmp_dir) = load_app_for_env(source, "local", &["debug"]);

    let component_name = parse_component_name("app:main");
    let component = app.component(&component_name);

    assert_eq!(component.wasm(), app_tmp_dir.path().join("custom.wasm"));
    assert_eq!(
        component.env().get("KEY").cloned(),
        Some("custom".to_string())
    );
    assert_eq!(
        component.env().get("COMMON_ONLY").cloned(),
        Some("common".to_string())
    );
    assert_eq!(
        component.env().get("ENV_ONLY").cloned(),
        Some("env".to_string())
    );
    assert_eq!(
        component.env().get("CUSTOM_ONLY").cloned(),
        Some("custom".to_string())
    );
    assert_eq!(
        component_applied_layers_trace(&component),
        vec![
            "app:main".to_string(),
            "app:main[app-env:local]".to_string(),
            "app:main[debug]".to_string(),
        ]
    );
}

#[test]
fn component_config_follows_template_environment_and_custom_preset_order() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local
            componentPresets: debug

        componentTemplates:
          base:
            config:
              timeout: 10
              attempts: 2
            presets:
              app-env:local:
                config:
                  timeout: 20
              debug:
                config:
                  timeout: 30

        components:
          app:main:
            templates: base
            componentWasm: main.wasm
    "# };

    let (app, _) = load_app_for_env(source, "local", &["debug"]);
    let component_name = parse_component_name("app:main");
    let component = app.component(&component_name);

    assert_eq!(
        component.config().as_ref(),
        Some(&serde_json::json!({"timeout": 30, "attempts": 2}))
    );
}

#[test]
fn test_component_environment_preset_selected_by_environment_name() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local
          cloud:
            server: cloud

        components:
          app:main:
            componentWasm: common.wasm
            env:
              COMMON_ONLY: common
            presets:
              app-env:local:
                componentWasm: local.wasm
                env:
                  ENV_ONLY: local
              app-env:cloud:
                componentWasm: cloud.wasm
                env:
                  ENV_ONLY: cloud
    "# };

    let (app, app_tmp_dir) = load_app_for_env(source, "cloud", &[]);

    let component_name = parse_component_name("app:main");
    let component = app.component(&component_name);

    assert_eq!(component.wasm(), app_tmp_dir.path().join("cloud.wasm"));
    assert_eq!(
        component.env().get("COMMON_ONLY").cloned(),
        Some("common".to_string())
    );
    assert_eq!(
        component.env().get("ENV_ONLY").cloned(),
        Some("cloud".to_string())
    );
    assert_eq!(
        component_applied_layers_trace(&component),
        vec![
            "app:main".to_string(),
            "app:main[app-env:cloud]".to_string(),
        ]
    );
}

#[test]
fn tool_provision_resolution_follows_component_template_common_environment_custom_order() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local
            componentPresets: debug

        componentTemplates:
          tool-base:
            config:
              templateOnly: true
              nested: { winner: template }
            env:
              TEMPLATE_ONLY: template

        components:
          app:main:
            componentWasm: main.wasm
            config:
              componentOnly: true
              nested: { winner: component }
            env:
              VALUE: component

        tools:
          grep:
            templates: tool-base
            config:
              commonOnly: true
              nested: { winner: common }
            env:
              VALUE: common
            presets:
              app-env:local:
                config:
                  environmentOnly: true
                  nested: { winner: environment }
                env:
                  VALUE: environment
              debug:
                config:
                  customOnly: true
                  nested: { winner: custom }
                env:
                  VALUE: custom
    "# };

    let (app, _tmp_dir) = load_app_for_env(source, "local", &["debug"]);
    let resolved = app
        .resolve_tool_provision(
            &ToolName::try_from("grep").unwrap(),
            &parse_component_name("app:main"),
        )
        .unwrap();
    let config = resolved.properties.config.unwrap();

    assert_eq!(config["componentOnly"], serde_json::json!(true));
    assert_eq!(config["templateOnly"], serde_json::json!(true));
    assert_eq!(config["commonOnly"], serde_json::json!(true));
    assert_eq!(config["environmentOnly"], serde_json::json!(true));
    assert_eq!(config["customOnly"], serde_json::json!(true));
    assert_eq!(config["nested"]["winner"], serde_json::json!("custom"));
    assert_eq!(resolved.properties.env["TEMPLATE_ONLY"], "template");
    assert_eq!(resolved.properties.env["VALUE"], "custom");
    assert_eq!(
        resolved
            .layer_properties
            .properties
            .applied_layers
            .iter()
            .map(|(id, selection)| match selection {
                Some(selection) => format!("{id}[{selection}]"),
                None => id.to_string(),
            })
            .collect::<Vec<_>>(),
        vec![
            "component:app:main",
            "tool:grep:template:tool-base",
            "tool:grep:common",
            "tool:grep:environment-presets[app-env:local]",
            "tool:grep:custom-presets[debug]",
        ]
    );
}

#[test]
fn environment_unknown_component_preset_is_rejected() {
    let errors = load_app_errors(indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local
            componentPresets: slow

        components:
          app:main:
            componentWasm: dummy-component.wasm
            presets:
              fast:
                env:
                  MODE: fast
    "# });

    assert_eq!(errors.len(), 1, "unexpected errors: {errors:?}");
    assert!(
        errors[0].contains("Unknown preset") && errors[0].contains("slow"),
        "unexpected error: {}",
        errors[0]
    );
    // The available presets are listed so the user can find the right name.
    assert!(
        errors[0].contains("fast"),
        "error should list available presets: {}",
        errors[0]
    );
}

#[test]
fn environment_known_component_preset_is_accepted() {
    let errors = load_app_errors(indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local
            componentPresets: fast

        components:
          app:main:
            componentWasm: dummy-component.wasm
            presets:
              fast:
                env:
                  MODE: fast
    "# });

    assert!(errors.is_empty(), "unexpected errors: {errors:?}");
}

#[test]
fn unknown_preset_selected_with_flag_is_rejected() {
    // A `--preset` value replaces the environment's list and would otherwise
    // be silently dropped during selection.
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        components:
          app:main:
            componentWasm: dummy-component.wasm
            presets:
              fast:
                env:
                  MODE: fast
    "# };

    let errors = load_app_errors_with_selector(source, &selector("local", &["slow"]));

    assert_eq!(errors.len(), 1, "unexpected errors: {errors:?}");
    assert!(
        errors[0].contains("Unknown preset")
            && errors[0].contains("slow")
            && errors[0].contains("--preset"),
        "unexpected error: {}",
        errors[0]
    );
}

#[test]
fn test_agent_resolution_order() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        components:
          app:main:
            componentWasm: dummy-component.wasm
            config:
              fallback: "fallback"
              nested:
                from_component: true
                deep:
                  keep: "component"
              replacedByScalar:
                should: "be replaced"
            env:
              KEY: fallback
              ONLY_FALLBACK: fb

        agents:
          test-agent:
            presets:
              app-env:local:
                config:
                  env: "env"
                  nested:
                    from_env: true
                  replacedByScalar:
                    still: "object"
                env:
                  KEY: env
              custom:
                config:
                  custom: "custom"
                  nested:
                    deep:
                      keep: "custom"
                      plus: "custom"
                  replacedByScalar: "scalar"
            config:
              common: "common"
              nested:
                from_common: true
                deep:
                  keep: "common"
            env:
              KEY: common
    "# };

    let (app, _app_tmp_dir) = load_app_for_env(source, "local", &["custom"]);

    with_resolved_agent(&app, "app:main", "test-agent", |agent| {
        assert_eq!(
            agent.config().cloned(),
            Some(json!({
                "fallback": "fallback",
                "env": "env",
                "custom": "custom",
                "common": "common",
                "nested": {
                    "from_component": true,
                    "from_env": true,
                    "from_common": true,
                    "deep": {
                        "keep": "custom",
                        "plus": "custom"
                    }
                },
                "replacedByScalar": "scalar"
            }))
        );

        assert_eq!(agent.env().get("KEY").cloned(), Some("env".to_string()));
        assert_eq!(
            agent.env().get("ONLY_FALLBACK").cloned(),
            Some("fb".to_string())
        );

        assert_eq!(agent.applied_layers().len(), 4);
    });
}

#[test]
fn test_agent_resolution_order_is_common_env_custom() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local
            componentPresets: debug

        components:
          app:main:
            componentWasm: dummy-component.wasm
            config:
              level: component
            env:
              KEY: component

        agents:
          test-agent:
            config:
              level: common
              commonOnly: true
            env:
              KEY: common
              COMMON_ONLY: common
            presets:
              app-env:local:
                config:
                  level: env
                  envOnly: true
                env:
                  KEY: env
                  ENV_ONLY: env
              debug:
                config:
                  level: custom
                  customOnly: true
                env:
                  KEY: custom
                  CUSTOM_ONLY: custom
    "# };

    let (app, _app_tmp_dir) = load_app_for_env(source, "local", &["debug"]);

    with_resolved_agent(&app, "app:main", "test-agent", |agent| {
        assert_eq!(
            agent.config().cloned(),
            Some(json!({
                "level": "custom",
                "commonOnly": true,
                "envOnly": true,
                "customOnly": true
            }))
        );
        assert_eq!(agent.env().get("KEY").cloned(), Some("custom".to_string()));
        assert_eq!(
            agent.env().get("COMMON_ONLY").cloned(),
            Some("common".to_string())
        );
        assert_eq!(
            agent.env().get("ENV_ONLY").cloned(),
            Some("env".to_string())
        );
        assert_eq!(
            agent.env().get("CUSTOM_ONLY").cloned(),
            Some("custom".to_string())
        );
        assert_eq!(
            agent_applied_layers_trace(agent),
            vec![
                "component:app:main".to_string(),
                "agent:test-agent:common".to_string(),
                "agent:test-agent:environment-presets[app-env:local]".to_string(),
                "agent:test-agent:custom-presets[debug]".to_string(),
            ]
        );
    });
}

#[test]
fn test_agent_custom_preset_falls_back_to_default() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        components:
          app:main:
            componentWasm: dummy-component.wasm
            # 'missing' is a known preset name (so selecting it is valid), but
            # test-agent below does not define it, exercising the fallback.
            presets:
              missing:
                componentWasm: dummy-component.wasm

        agents:
          test-agent:
            config:
              source: common
            presets:
              default-custom:
                default: true
                config:
                  selected: default-custom
              another-custom:
                config:
                  selected: another-custom
    "# };

    let (app, _app_tmp_dir) = load_app_for_env(source, "local", &["missing"]);

    with_resolved_agent(&app, "app:main", "test-agent", |agent| {
        assert_eq!(
            agent.config().cloned(),
            Some(json!({
                "source": "common",
                "selected": "default-custom"
            }))
        );
        assert_eq!(
            agent_applied_layers_trace(agent),
            vec![
                "component:app:main".to_string(),
                "agent:test-agent:common".to_string(),
                "agent:test-agent:custom-presets[default-custom]".to_string(),
            ]
        );
    });
}

#[test]
fn test_agent_environment_preset_selected_by_environment_name() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local
          cloud:
            server: cloud

        components:
          app:main:
            componentWasm: dummy-component.wasm

        agents:
          test-agent:
            config:
              source: common
            presets:
              app-env:local:
                config:
                  envPreset: local
              app-env:cloud:
                config:
                  envPreset: cloud
    "# };

    let (app, _app_tmp_dir) = load_app_for_env(source, "cloud", &[]);

    with_resolved_agent(&app, "app:main", "test-agent", |agent| {
        assert_eq!(
            agent.config().cloned(),
            Some(json!({
                "source": "common",
                "envPreset": "cloud"
            }))
        );
        assert_eq!(
            agent_applied_layers_trace(agent),
            vec![
                "component:app:main".to_string(),
                "agent:test-agent:common".to_string(),
                "agent:test-agent:environment-presets[app-env:cloud]".to_string(),
            ]
        );
    });
}
