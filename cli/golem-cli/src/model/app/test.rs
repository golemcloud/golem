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

mod bindings;
mod presets;
mod validation;

use crate::bridge_gen::{BridgeMode, bridge_client_directory_name};
use crate::fs;
use crate::model::app::{
    AgentLayerId, Application, ApplicationPreload, ComponentDependency, ComponentLayerApplyContext,
    ComponentLayerId, ComponentPresetSelector, EnvironmentToolBridgeRequests, SubjectSource,
    ToolName,
};
use crate::model::app_raw;
use crate::model::cascade::property::Property;
use crate::model::cascade::property::optional::OptionalPropertyTraceElem;
use crate::model::config::resolver::ConfigSourcePlan;
use crate::model::language::GuestLanguage;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::application::ApplicationName;
use golem_common::model::component::ComponentName;
use golem_common::model::environment::EnvironmentName;
use golem_common::schema::config::{
    ConfigFieldKind, ConfigFieldSchema, ConfigOrigin, ConfigSchema,
};
use golem_common::schema::{NamedFieldType, SchemaGraph, SchemaType, SchemaValue};
use indoc::indoc;
use itertools::Itertools;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use tempfile::TempDir;
use test_r::test;

#[test]
fn config_catalog_resolves_installed_package_defaults_and_local_overrides() {
    let source = indoc! { r#"
        app: catalog-app
        environments:
          local: { server: local }
        componentTemplates:
          agent-settings:
            config:
              settings: { templated: template }
        components:
          app:main:
            componentWasm: main.wasm
            config:
              settings: { componentOnly: component, packageOnly: component }
        agents:
          test-agent:
            package: utilities
            templates: agent-settings
            config:
              settings: { localOnly: local }
    "# };
    let (mut app, tmp) = load_app_for_env(source, "local", &[]);
    let package_source = tmp.path().join("package-manifest.json");
    app.package_agent_defaults.insert(
        parse_agent_type_name("test-agent"),
        super::WithSource::new(
            package_source.clone(),
            super::PackageAgentDefaults {
                agent: serde_json::from_value(json!({
                    "config": {"settings": {
                        "packageOnly": "package",
                        "required": "package-required",
                        "templated": "package"
                    }}
                }))
                .unwrap(),
                origin: golem_common::model::component_metadata::ConfigPackageOrigin {
                    source: "utilities.golem".into(),
                    package_digest: "sha256:package-content".into(),
                },
            },
        ),
    );
    let schema = ConfigSchema {
        graph: SchemaGraph::empty(),
        descriptors: BTreeMap::new(),
        fields: vec![ConfigFieldSchema {
            path: vec!["settings".into()],
            kind: ConfigFieldKind::Static,
            value_type: SchemaType::record(
                [
                    "componentOnly",
                    "packageOnly",
                    "required",
                    "templated",
                    "localOnly",
                ]
                .into_iter()
                .map(|name| NamedFieldType {
                    name: name.into(),
                    body: SchemaType::string(),
                    metadata: Default::default(),
                })
                .collect(),
            ),
            default: None,
        }],
    };
    let code = ConfigOrigin {
        file: "metadata.wasm".into(),
        path: vec![],
        layer: "code".into(),
        package: None,
    };
    with_resolved_agent(&app, "app:main", "test-agent", |agent| {
        let plan = app
            .resolve_config(&schema, agent.config_layers(), &code)
            .unwrap();
        assert_eq!(
            plan[0].source,
            ConfigSourcePlan::Static(SchemaValue::Record {
                fields: [
                    "component",
                    "package",
                    "package-required",
                    "template",
                    "local"
                ]
                .into_iter()
                .map(|value| SchemaValue::String(value.into()))
                .collect()
            })
        );
        for field in ["packageOnly", "required"] {
            let origin = &plan[0].origins[&vec!["settings".into(), field.into()]];
            assert_eq!(origin.file, package_source);
            assert_eq!(origin.layer, "agent:test-agent:package");
            assert_eq!(origin.package.as_ref().unwrap().source, "utilities.golem");
            assert_eq!(
                origin.package.as_ref().unwrap().package_digest,
                "sha256:package-content"
            );
            assert_eq!(
                agent.config_source_at(&["settings".into(), field.into()]),
                Some(package_source.as_path())
            );
            assert_eq!(
                origin.path,
                vec!["agents", "test-agent", "config", "settings", field]
            );
        }
        for field in ["componentOnly", "templated", "localOnly"] {
            assert_eq!(
                agent.config_source_at(&["settings".into(), field.into()]),
                Some(tmp.path().join("golem.yaml").as_path())
            );
        }
        let origin = |field: &str| &plan[0].origins[&vec!["settings".into(), field.into()]];
        assert_eq!(origin("componentOnly").layer, "component:app:main:common");
        assert!(origin("componentOnly").package.is_none());
        assert!(origin("templated").package.is_none());
        assert!(origin("localOnly").package.is_none());
        assert_eq!(
            origin("templated").path,
            vec![
                "componentTemplates",
                "agent-settings",
                "config",
                "settings",
                "templated"
            ]
        );
        assert_eq!(origin("localOnly").layer, "agent:test-agent:common");
    });
    app.agents.remove(&parse_agent_type_name("test-agent"));
    assert!(app.agent_ids().any(|name| name.0 == "test-agent"));
    assert_eq!(
        app.agent_declaration_source(&parse_agent_type_name("test-agent")),
        Some(package_source.as_path())
    );
    let mut schema = schema;
    if let SchemaType::Record { fields, .. } = &mut schema.fields[0].value_type {
        fields.retain(|field| field.name != "localOnly");
    }
    with_resolved_agent(&app, "app:main", "test-agent", |agent| {
        let plan = app
            .resolve_config(&schema, agent.config_layers(), &code)
            .unwrap();
        assert_eq!(
            plan[0].source,
            ConfigSourcePlan::Static(SchemaValue::Record {
                fields: ["component", "package", "package-required", "package"]
                    .into_iter()
                    .map(|value| SchemaValue::String(value.into()))
                    .collect(),
            })
        );
        assert_eq!(
            plan[0].origins[&vec!["settings".into(), "templated".into()]]
                .package
                .as_ref()
                .unwrap()
                .source,
            "utilities.golem"
        );
    });
}

#[test]
fn config_catalog_resolves_retained_agent_and_tool_layers() {
    let source = indoc! { r#"
        app: catalog-app
        environments:
          local:
            server: local
        config:
          local:
            selected: CATALOG_BODY
            live: { $kind: shared }
        componentTemplates:
          base:
            config:
              setting: { left: 1, right: 2 }
        components:
          app:main:
            templates: base
            componentWasm: main.wasm
        agents:
          test-agent:
            config:
              setting: { $config: selected }
            presets:
              app-env:local:
                config: { integration: { $config: live } }
        tools:
          grep:
            config:
              setting: { $config: selected }
    "# };
    let schema = ConfigSchema {
        graph: SchemaGraph::empty(),
        descriptors: BTreeMap::new(),
        fields: vec![
            ConfigFieldSchema {
                path: vec!["setting".into()],
                kind: ConfigFieldKind::Static,
                value_type: SchemaType::record(vec![
                    NamedFieldType {
                        name: "left".into(),
                        body: SchemaType::u32(),
                        metadata: Default::default(),
                    },
                    NamedFieldType {
                        name: "right".into(),
                        body: SchemaType::u32(),
                        metadata: Default::default(),
                    },
                ]),
                default: None,
            },
            ConfigFieldSchema {
                path: vec!["integration".into()],
                kind: ConfigFieldKind::Shared,
                value_type: SchemaType::option(SchemaType::string()),
                default: None,
            },
            ConfigFieldSchema {
                path: vec!["port".into()],
                kind: ConfigFieldKind::Static,
                value_type: SchemaType::u32(),
                default: Some(SchemaValue::U32(4000)),
            },
        ],
    };
    for (body, valid) in [("{ left: 13, right: 29 }", true), ("{ left: 13 }", false)] {
        let (app, tmp) = load_app_for_env(&source.replace("CATALOG_BODY", body), "local", &[]);
        let code = ConfigOrigin {
            file: "metadata.wasm".into(),
            path: vec![],
            layer: "code".into(),
            package: None,
        };
        with_resolved_agent(&app, "app:main", "test-agent", |agent| {
            let result = app.resolve_config(&schema, agent.config_layers(), &code);
            assert_eq!(result.is_ok(), valid);
            if let Ok(plan) = result {
                assert_eq!(
                    plan[0].source,
                    ConfigSourcePlan::Static(SchemaValue::Record {
                        fields: vec![SchemaValue::U32(13), SchemaValue::U32(29)]
                    })
                );
                assert_eq!(
                    plan[1].source,
                    ConfigSourcePlan::Shared {
                        catalog_path: vec!["live".into()]
                    }
                );
                assert_eq!(
                    plan[1].origins[&vec!["integration".into()]].path,
                    vec![
                        "agents",
                        "test-agent",
                        "presets",
                        "app-env:local",
                        "config",
                        "integration"
                    ]
                );
                assert_eq!(
                    plan[0].catalog_origin.as_ref().unwrap().file,
                    tmp.path().join("golem.yaml")
                );
                assert_eq!(
                    plan[2].source,
                    ConfigSourcePlan::Static(SchemaValue::U32(4000))
                );
                assert_eq!(plan[2].origins[&vec!["port".into()]].layer, "code");
                let mut next_schema = schema.clone();
                next_schema.fields[2].default = Some(SchemaValue::U32(5000));
                let next = app
                    .resolve_config(&next_schema, agent.config_layers(), &code)
                    .unwrap();
                assert_eq!(next[0].source, plan[0].source);
                assert_eq!(
                    next[2].source,
                    ConfigSourcePlan::Static(SchemaValue::U32(5000))
                );
                assert_eq!(
                    plan[2].source,
                    ConfigSourcePlan::Static(SchemaValue::U32(4000))
                );
            }
        });
        let tool = app
            .resolve_tool_provision(
                &ToolName::try_from("grep").unwrap(),
                &parse_component_name("app:main"),
            )
            .unwrap();
        let result = app.resolve_config(&schema, &tool.layer_properties.config_layers, &code);
        assert_eq!(result.is_ok(), valid);
        if let Ok(plan) = result {
            assert_eq!(plan[1].source, ConfigSourcePlan::SharedAbsence);
        }
    }
}

#[test]
fn config_catalog_sources_preserve_files_and_reject_duplicate_roots() {
    let tmp = tempfile::tempdir().unwrap();
    let root_source = tmp.path().join("golem.yaml");
    let catalog_source = tmp.path().join("included.yaml");
    for duplicate in [false, true] {
        let mut root = indoc! {r#"
            app: catalog-app
            environments:
              local: { server: local }
            components:
              app:main:
                componentWasm: main.wasm
                config: { setting: { $config: values.port } }
        "#}
        .to_owned();
        if duplicate {
            root.push_str("\nconfig:\n  local:\n    values: { other: 19 }\n");
        }
        let apps = vec![
            app_raw::ApplicationWithSource::from_yaml_string(root_source.clone(), &root).unwrap(),
            app_raw::ApplicationWithSource::from_yaml_string(
                catalog_source.clone(),
                "config:\n  local:\n    values: { port: 8123 }\n",
            )
            .unwrap(),
        ];
        let preload = Application::preload_from_raw_apps(&apps)
            .into_product()
            .0
            .unwrap();
        let (app, _, errors) = Application::from_raw_apps(
            tmp.path().to_path_buf(),
            preload.application_name,
            preload.environments,
            preload.local_server,
            selector("local", &[]),
            apps,
        )
        .into_product();
        if duplicate {
            assert!(
                errors
                    .iter()
                    .any(|error| error.contains("included.yaml:config.local.values")
                        && error.contains("golem.yaml:config.local.values")),
                "{errors:?}"
            );
        } else {
            assert!(errors.is_empty(), "{errors:?}");
            let app = app.unwrap();
            let schema = ConfigSchema {
                graph: SchemaGraph::empty(),
                descriptors: BTreeMap::new(),
                fields: vec![ConfigFieldSchema {
                    path: vec!["setting".into()],
                    kind: ConfigFieldKind::Static,
                    value_type: SchemaType::u32(),
                    default: None,
                }],
            };
            let code = ConfigOrigin {
                file: "metadata.wasm".into(),
                path: vec![],
                layer: "code".into(),
                package: None,
            };
            let component_name = parse_component_name("app:main");
            let component = app.component(&component_name);
            let plan = app
                .resolve_config(&schema, component.config_layers(), &code)
                .unwrap();
            assert_eq!(
                plan[0].source,
                ConfigSourcePlan::Static(SchemaValue::U32(8123))
            );
            assert_eq!(
                plan[0].origins[&vec!["setting".into()]].file,
                catalog_source
            );
            assert_eq!(
                plan[0].origins[&vec!["setting".into()]].path,
                vec!["config", "local", "values", "port"]
            );
        }
    }
}

#[test]
fn node_http_routers_require_resolved_typescript_language() {
    for language in [
        None,
        Some("ts"),
        Some("rust"),
        Some("scala"),
        Some("moonbit"),
        Some("effect"),
    ] {
        for location in [
            "absent",
            "component",
            "template",
            "component-preset",
            "template-preset",
        ] {
            for routers in [json!({}), json!({"3000": {"name": "Web", "mount": "/"}})] {
                let mut manifest = json!({
                    "app": "hello-app",
                    "environments": {"local": {"server": "local", "componentPresets": "selected"}},
                    "componentTemplates": {"base": {
                        "componentWasm": "main.wasm", "presets": {"selected": {}}
                    }},
                    "components": {"app:main": {"templates": "base", "presets": {"selected": {}}}}
                });
                if let Some(language) = language {
                    manifest["componentTemplates"]["base"]["guestLanguage"] = json!(language);
                }
                match location {
                    "component" => manifest["components"]["app:main"]["nodeHttpRouters"] = routers,
                    "template" => {
                        manifest["componentTemplates"]["base"]["nodeHttpRouters"] = routers
                    }
                    "component-preset" => {
                        manifest["components"]["app:main"]["presets"]["selected"]["nodeHttpRouters"] =
                            routers
                    }
                    "template-preset" => {
                        manifest["componentTemplates"]["base"]["presets"]["selected"]["nodeHttpRouters"] =
                            routers
                    }
                    "absent" => (),
                    _ => unreachable!(),
                }
                let errors = load_app_errors(&serde_yaml::to_string(&manifest).unwrap());
                if location == "absent" || language == Some("ts") {
                    assert!(errors.is_empty(), "{language:?}/{location}: {errors:#?}");
                } else {
                    assert_eq!(errors.len(), 1, "{language:?}/{location}: {errors:#?}");
                    assert!(errors[0].contains("app:main"), "{errors:#?}");
                    assert!(
                        errors[0].contains("nodeHttpRouters requires TypeScript"),
                        "{errors:#?}"
                    );
                }
            }
        }
    }
}

#[test]
fn node_http_router_names_mounts_and_serialization() {
    let mut manifest = json!({
        "app": "hello-app",
        "environments": {"local": {"server": "local"}},
        "componentTemplates": {"base": {"guestLanguage": "ts"}},
        "components": {"app:main": {
            "templates": "base", "componentWasm": "main.wasm",
            "build": [{"command": "npx rollup -c"}]
        }}
    });
    for (field, value, valid) in [
        ("name", "Web", true),
        ("name", "Web_API", true),
        ("name", "Web-Api2", true),
        ("name", "Web_Api-V2", true),
        ("name", "Web-1", false),
        ("name", "Web__API", false),
        ("name", "Web--API", false),
        ("name", "Web_-API", false),
        ("name", "Web-_API", false),
        ("name", "_Web", false),
        ("name", "Web-", false),
        ("name", "Wéb", false),
        ("name", "", false),
        ("mount", "/", true),
        ("mount", "/%2A", true),
        ("mount", "/%241", true),
        ("mount", "/%7Bid%7D", true),
        ("mount", "/%252f", true),
        ("mount", "/caf%C3%A9", true),
        ("mount", "/v1/a-._~!&'()+,;=:@", true),
        ("mount", "/%", false),
        ("mount", "/%GG", false),
        ("mount", "/%C3%28", false),
        ("mount", "/%ED%A0%80", false),
        ("mount", "/%FF", false),
        ("mount", "/.", false),
        ("mount", "/a/%2e%2e", false),
        ("mount", "/a%2Fb", false),
        ("mount", "/a%5Cb", false),
        ("mount", "/%00", false),
        ("mount", "/%1F", false),
        ("mount", "/%7F", false),
        ("mount", "/café", false),
        ("mount", "/*", false),
        ("mount", "/$1", false),
        ("mount", "/?q=1", false),
        ("mount", "/#fragment", false),
        ("mount", "/v1/", false),
        ("mount", "//", false),
        ("mount", "/a//b", false),
        ("mount", "relative", false),
    ] {
        let mut router =
            json!({"name": "Web", "mount": "/", "auth": false, "cors": ["*", "custom-origin"]});
        router[field] = json!(value);
        let table = json!({"3000": router});
        manifest["components"]["app:main"]["nodeHttpRouters"] = table.clone();
        let yaml = serde_yaml::to_string(&manifest).unwrap();
        let errors = load_app_errors(&yaml);
        if valid {
            assert!(errors.is_empty(), "{field}={value:?}: {errors:#?}");
            let (app, _dir) = load_app_for_env(&yaml, "local", &[]);
            let name = parse_component_name("app:main");
            let component = app.component(&name);
            let app_raw::BuildCommand::External(command) = &component.build_commands()[0] else {
                panic!("external command expected")
            };
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&command.env["GOLEM_NODE_HTTP_ROUTERS"])
                    .unwrap(),
                table
            );
        } else {
            assert_eq!(errors.len(), 1, "{field}={value:?}: {errors:#?}");
            for expected in [
                "app:main",
                "golem.yaml",
                "3000",
                &format!("nodeHttpRouters.{field}"),
            ] {
                assert!(errors[0].contains(expected), "{errors:#?}");
            }
        }
    }
    for (second_name, valid) in [("Web", false), ("web", true)] {
        manifest["components"]["app:main"]["nodeHttpRouters"] = json!({
            "3000": {"name": "Web", "mount": "/"},
            "3001": {"name": second_name, "mount": "/other"}
        });
        let errors = load_app_errors(&serde_yaml::to_string(&manifest).unwrap());
        assert_eq!(errors.is_empty(), valid, "{errors:#?}");
        if !valid {
            assert_eq!(errors.len(), 1);
            for expected in ["nodeHttpRouters.name", "Web", "3000", "3001"] {
                assert!(errors[0].contains(expected), "{errors:#?}");
            }
        }
    }
}

#[test]
fn node_http_router_effective_table_validation_preserves_raw_history() {
    let source = indoc! { r#"
        app: hello-app
        environments:
          local: { server: local }
        componentTemplates:
          unused:
            nodeHttpRouters:
              "9000": { name: Bad-1, mount: /* }
          base:
            guestLanguage: ts
            nodeHttpRouters:
              "3000": { name: Web, mount: /* }
              "3001": { name: Web, mount: / }
            presets:
              broken: {}
              replaced:
                nodeHttpRouters:
                  "3002": { name: Web, mount: /%252f }
              cleared: { nodeHttpRouters: {} }
              unused:
                nodeHttpRouters:
                  "3003": { name: Bad-1, mount: /* }
        components:
          app:main:
            templates: base
            componentWasm: main.wasm
            build: [{ command: npx rollup -c }]
          app:other:
            templates: base
            componentWasm: other.wasm
    "# };
    assert!(!load_app_errors_with_selector(source, &selector("local", &["broken"])).is_empty());
    for (preset, expected) in [
        (
            "replaced",
            json!({"3002": {"name": "Web", "mount": "/%252f"}}),
        ),
        ("cleared", json!({})),
    ] {
        let (app, _dir) = load_app_for_env(source, "local", &[preset]);
        let name = parse_component_name("app:main");
        let component = app.component(&name);
        let trace = serde_json::to_value(component.layer_properties()).unwrap();
        assert_eq!(trace["nodeHttpRouters"]["value"], expected);
        let overrides: Vec<_> = trace["nodeHttpRouters"]["trace"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| entry["type"] == "override")
            .collect();
        assert_eq!(overrides.len(), 2);
        assert_eq!(overrides[0]["value"]["3000"]["mount"], "/*");
        assert_eq!(overrides[0]["value"]["3001"]["name"], "Web");
        assert_eq!(overrides[1]["selection"], preset);
        assert_eq!(overrides[1]["value"], expected);
        assert!(trace.get("nodeHttpRoutersOrigin").is_none());
        let app_raw::BuildCommand::External(command) = &component.build_commands()[0] else {
            panic!("external command expected")
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&command.env["GOLEM_NODE_HTTP_ROUTERS"])
                .unwrap(),
            expected
        );
    }
}

#[test]
fn node_http_router_errors_identify_defining_file_layer_and_preset() {
    let tmp_dir = tempfile::tempdir().unwrap();
    let root = tmp_dir.path().join("components.yaml");
    let template = tmp_dir.path().join("templates.yaml");
    fs::write(
        &root,
        indoc! { r#"
        app: hello-app
        environments:
          local: { server: local }
        components:
          app:main:
            templates: base
            componentWasm: main.wasm
    "# },
    )
    .unwrap();
    for (preset, defining_preset) in [
        (vec!["first", "second", "skip"], "second"),
        (vec!["second", "first", "skip"], "first"),
        (vec!["skip"], "app-env:local"),
        (vec![], "first"),
        (vec!["unmatched"], "first"),
    ] {
        fs::write(
            &template,
            indoc! { r#"
            componentTemplates:
              base:
                guestLanguage: ts
                nodeHttpRouters:
                  "3000": { name: Bad-1, mount: / }
                presets:
                  app-env:local:
                    nodeHttpRouters:
                      "3000": { name: Bad-1, mount: / }
                  first:
                    nodeHttpRouters:
                      "3000": { name: Bad-1, mount: / }
                  second:
                    nodeHttpRouters:
                      "3000": { name: Bad-1, mount: / }
                  skip: {}
              unused:
                presets:
                  unmatched: {}
        "# },
        )
        .unwrap();
        let raw_apps = vec![
            app_raw::ApplicationWithSource::from_yaml_file(&root).unwrap(),
            app_raw::ApplicationWithSource::from_yaml_file(&template).unwrap(),
        ];
        let (preload, warns, errors) = Application::preload_from_raw_apps(&raw_apps).into_product();
        assert!(warns.is_empty() && errors.is_empty());
        let preload = preload.unwrap();
        let (_, _, errors) = Application::from_raw_apps(
            tmp_dir.path().to_path_buf(),
            preload.application_name,
            preload.environments,
            preload.local_server,
            selector("local", &preset),
            raw_apps,
        )
        .into_product();
        let errors: Vec<String> = errors
            .into_iter()
            .map(strip_ansi_escapes::strip_str)
            .collect();
        assert_eq!(errors.len(), 1, "{errors:#?}");
        for expected in [
            "templates.yaml",
            "base",
            "app:main",
            defining_preset,
            "3000",
            "nodeHttpRouters.name",
        ] {
            assert!(errors[0].contains(expected), "{errors:#?}");
        }
        let source_context = errors[0]
            .lines()
            .find(|line| line.trim_start().starts_with("router source:"))
            .unwrap();
        assert!(
            source_context.trim_end().ends_with("templates.yaml"),
            "{errors:#?}"
        );
        let preset_context = errors[0]
            .lines()
            .find(|line| line.trim_start().starts_with("preset:"))
            .unwrap();
        assert!(
            preset_context.trim_end().ends_with(defining_preset),
            "{errors:#?}"
        );
    }
}

#[test]
fn node_http_router_layers_replace_clear_and_reserve_build_configuration() {
    let source = indoc! { r#"
        app: hello-app
        environments:
          local:
            server: local
        componentTemplates:
          base:
            guestLanguage: ts
            nodeHttpRouters:
              "3000": { name: Template, mount: /template }
            build:
              - command: npx rollup -c
                env: { GOLEM_NODE_HTTP_ROUTERS: authored, OTHER: retained }
            presets:
              inherited: {}
              debug:
                nodeHttpRouters:
                  "3001": { name: Preset, mount: /preset, auth: true }
              cleared:
                nodeHttpRouters: {}
        components:
          app:main:
            templates: base
            componentWasm: main.wasm
    "# };
    for (preset, expected) in [
        (
            None,
            serde_json::json!({"3000": {"name": "Template", "mount": "/template"}}),
        ),
        (
            Some("debug"),
            serde_json::json!({"3001": {"name": "Preset", "mount": "/preset", "auth": true}}),
        ),
        (Some("cleared"), serde_json::json!({})),
    ] {
        let selected = preset.into_iter().collect::<Vec<_>>();
        let (app, _) = load_app_for_env(source, "local", &selected);
        let name = parse_component_name("app:main");
        let component = app.component(&name);
        let app_raw::BuildCommand::External(command) = &component.build_commands()[0] else {
            panic!("external command expected")
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&command.env["GOLEM_NODE_HTTP_ROUTERS"])
                .unwrap(),
            expected
        );
        assert_eq!(command.env["OTHER"], "retained");
        assert!(!component.env().contains_key("GOLEM_NODE_HTTP_ROUTERS"));
    }
}

#[test]
fn tool_provision_files_retain_their_defining_manifest_source() {
    let tmp_dir = tempfile::tempdir().unwrap();
    let root = tmp_dir.path().join("golem.yaml");
    let template_source = tmp_dir.path().join("templates/component.yaml");
    let component_source = tmp_dir.path().join("components/component.yaml");
    std::fs::create_dir_all(template_source.parent().unwrap()).unwrap();
    std::fs::create_dir_all(component_source.parent().unwrap()).unwrap();
    fs::write(
        &root,
        indoc! {r#"
            app: hello-app
            environments:
              local:
                server: local
            tools:
              grep:
                files:
                  - sourcePath: tool.txt
                    targetPath: /tool.txt
        "#},
    )
    .unwrap();
    fs::write(
        &template_source,
        indoc! {r#"
            componentTemplates:
              component-base:
                files:
                  - sourcePath: template.txt
                    targetPath: /template.txt
        "#},
    )
    .unwrap();
    fs::write(
        &component_source,
        indoc! {r#"
            components:
              app:main:
                templates: component-base
                componentWasm: main.wasm
                files:
                  - sourcePath: component.txt
                    targetPath: /component.txt
        "#},
    )
    .unwrap();
    let raw_apps = vec![
        app_raw::ApplicationWithSource::from_yaml_file(&root).unwrap(),
        app_raw::ApplicationWithSource::from_yaml_file(&template_source).unwrap(),
        app_raw::ApplicationWithSource::from_yaml_file(&component_source).unwrap(),
    ];
    let preload = Application::preload_from_raw_apps(&raw_apps)
        .into_product()
        .0
        .unwrap();
    let app = Application::from_raw_apps(
        tmp_dir.path().to_path_buf(),
        preload.application_name,
        preload.environments,
        preload.local_server,
        selector("local", &[]),
        raw_apps,
    )
    .into_product()
    .0
    .unwrap();

    let resolved = app
        .resolve_tool_provision(
            &ToolName::try_from("grep").unwrap(),
            &parse_component_name("app:main"),
        )
        .unwrap();

    assert_eq!(resolved.properties.files.len(), 3);
    assert_eq!(resolved.properties.files[0].source, template_source);
    assert_eq!(resolved.properties.files[1].source, component_source);
    assert_eq!(resolved.properties.files[2].source, root);

    let component_name = parse_component_name("app:main");
    let component = app.component(&component_name);
    let sources = component
        .files()
        .iter()
        .map(|file| file.source.as_url().to_file_path().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        sources,
        [
            template_source.parent().unwrap().join("template.txt"),
            component_source.parent().unwrap().join("component.txt"),
        ]
    );
}

#[test]
fn agent_files_retain_each_layer_source_and_merge_order() {
    for mode in ["append", "prepend", "replace"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("golem.yaml");
        let template = dir.path().join("templates/golem.yaml");
        let agent_template = dir.path().join("agent-template/golem.yaml");
        let component = dir.path().join("components/golem.yaml");
        let agent_source = dir.path().join("agents/golem.yaml");
        for path in [&template, &agent_template, &component, &agent_source] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
        }
        fs::write(
            &root,
            "app: provenance\nenvironments:\n  local:\n    server: local\n",
        )
        .unwrap();
        fs::write(&template, "componentTemplates:\n  base:\n    files:\n    - sourcePath: shared.txt\n      targetPath: /template.txt\n").unwrap();
        fs::write(&agent_template, "componentTemplates:\n  agent-base:\n    files:\n    - sourcePath: shared.txt\n      targetPath: /agent-template.txt\n").unwrap();
        fs::write(&component, "components:\n  app:main:\n    templates: base\n    dir: build\n    componentWasm: main.wasm\n    files:\n    - sourcePath: shared.txt\n      targetPath: /component.txt\n").unwrap();
        fs::write(&agent_source, format!(
            "agents:\n  Reader:\n    templates: agent-base\n    files:\n    - sourcePath: shared.txt\n      targetPath: /agent.txt\n    presets:\n      app-env:local:\n        filesMergeMode: prepend\n        files:\n        - sourcePath: environment.txt\n          targetPath: /environment.txt\n      debug:\n        filesMergeMode: {mode}\n        files:\n        - sourcePath: debug.txt\n          targetPath: /debug.txt\n"
        )).unwrap();
        let declarations = [
            (&template, "shared.txt", "template bytes"),
            (&component, "shared.txt", "component bytes"),
            (&agent_template, "shared.txt", "agent template bytes"),
            (&agent_source, "shared.txt", "agent bytes"),
            (&agent_source, "environment.txt", "environment bytes"),
            (&agent_source, "debug.txt", "debug bytes"),
        ];
        for (source, file, bytes) in declarations {
            fs::write(source.parent().unwrap().join(file), bytes).unwrap();
        }
        let raw_apps = [&root, &template, &agent_template, &component, &agent_source]
            .into_iter()
            .map(|source| app_raw::ApplicationWithSource::from_yaml_file(source).unwrap())
            .collect::<Vec<_>>();
        let preload = Application::preload_from_raw_apps(&raw_apps)
            .into_product()
            .0
            .unwrap();
        let (app, _, errors) = Application::from_raw_apps(
            dir.path().into(),
            preload.application_name,
            preload.environments,
            preload.local_server,
            selector("local", &["debug"]),
            raw_apps,
        )
        .into_product();
        assert!(errors.is_empty(), "{errors:?}");
        let app = app.unwrap();
        let name = parse_component_name("app:main");
        assert_eq!(
            app.component(&name).component_dir(),
            component.parent().unwrap().join("build")
        );
        with_resolved_agent(&app, "app:main", "Reader", |agent| {
            let expected = match mode {
                "append" => vec![4, 0, 1, 2, 3, 5],
                "prepend" => vec![5, 4, 0, 1, 2, 3],
                "replace" => vec![5],
                _ => unreachable!(),
            };
            assert_eq!(agent.files().len(), expected.len());
            for (file, index) in agent.files().iter().zip(expected) {
                let (source, path, bytes) = declarations[index];
                assert_eq!(&file.source, source);
                assert_eq!(file.file.source_path, path);
                assert_eq!(
                    fs::read_to_string(file.source.parent().unwrap().join(&file.file.source_path))
                        .unwrap(),
                    bytes
                );
            }
        });
    }
}

#[test]
fn tool_template_files_retain_the_template_manifest_source() {
    let tmp_dir = tempfile::tempdir().unwrap();
    let root = tmp_dir.path().join("golem.yaml");
    let template_source = tmp_dir.path().join("templates/tools.yaml");
    let component_source = tmp_dir.path().join("components/component.yaml");
    std::fs::create_dir_all(template_source.parent().unwrap()).unwrap();
    std::fs::create_dir_all(component_source.parent().unwrap()).unwrap();
    fs::write(
        &root,
        indoc! {r#"
            app: hello-app
            environments:
              local:
                server: local
            tools:
              grep:
                templates: tool-base
        "#},
    )
    .unwrap();
    fs::write(
        &template_source,
        indoc! {r#"
            componentTemplates:
              tool-base:
                files:
                  - sourcePath: template.txt
                    targetPath: /template.txt
        "#},
    )
    .unwrap();
    fs::write(
        &component_source,
        indoc! {r#"
            components:
              app:main:
                componentWasm: main.wasm
        "#},
    )
    .unwrap();
    let raw_apps = vec![
        app_raw::ApplicationWithSource::from_yaml_file(&root).unwrap(),
        app_raw::ApplicationWithSource::from_yaml_file(&template_source).unwrap(),
        app_raw::ApplicationWithSource::from_yaml_file(&component_source).unwrap(),
    ];
    let preload = Application::preload_from_raw_apps(&raw_apps)
        .into_product()
        .0
        .unwrap();
    let app = Application::from_raw_apps(
        tmp_dir.path().to_path_buf(),
        preload.application_name,
        preload.environments,
        preload.local_server,
        selector("local", &[]),
        raw_apps,
    )
    .into_product()
    .0
    .unwrap();

    let resolved = app
        .resolve_tool_provision(
            &ToolName::try_from("grep").unwrap(),
            &parse_component_name("app:main"),
        )
        .unwrap();

    assert_eq!(resolved.properties.files.len(), 1);
    assert_eq!(resolved.properties.files[0].source, template_source);
}

#[test]
fn malformed_tool_declarations_are_reported_together() {
    let errors = load_app_errors(indoc! { r#"
        app: hello-app
        environments:
          local:
            server: local
        components:
          app:main:
            componentWasm: main.wasm
        tools:
          middleware: {}
          Bad_Name: {}
          grep:
            unsupported: true
    "# });

    assert_eq!(errors.len(), 2, "unexpected errors: {errors:#?}");
    assert!(errors.iter().any(|error| error.contains("InvalidName")));
    assert!(
        errors
            .iter()
            .any(|error| error.contains("InvalidDeclaration"))
    );
}

#[test]
fn duplicate_tool_declaration_is_reported_when_the_first_declaration_is_malformed() {
    let tmp_dir = tempfile::tempdir().unwrap();
    let root = tmp_dir.path().join("golem.yaml");
    let included = tmp_dir.path().join("included.yaml");
    fs::write(
        &root,
        indoc! {r#"
            app: hello-app
            environments:
              local:
                server: local
            components:
              app:main:
                componentWasm: main.wasm
            tools:
              grep:
                unsupported: true
        "#},
    )
    .unwrap();
    fs::write(
        &included,
        indoc! {r#"
            tools:
              grep: {}
        "#},
    )
    .unwrap();
    let raw_apps = vec![
        app_raw::ApplicationWithSource::from_yaml_file(&root).unwrap(),
        app_raw::ApplicationWithSource::from_yaml_file(&included).unwrap(),
    ];
    let preload = Application::preload_from_raw_apps(&raw_apps)
        .into_product()
        .0
        .unwrap();
    let (_, _, errors) = Application::from_raw_apps(
        tmp_dir.path().to_path_buf(),
        preload.application_name,
        preload.environments,
        preload.local_server,
        selector("local", &[]),
        raw_apps,
    )
    .into_product();

    assert!(
        errors
            .iter()
            .any(|error| error.contains("InvalidDeclaration")),
        "unexpected errors: {errors:#?}"
    );
    assert!(
        errors
            .iter()
            .any(|error| error.contains("DuplicateDeclaration")),
        "unexpected errors: {errors:#?}"
    );
}

#[test]
fn mcp_imports_keep_order_and_reject_duplicate_environment_sources() {
    let source = indoc! {r#"
        app: hello-app
        environments:
          local:
            server: local
        components:
          app:main:
            componentWasm: main.wasm
        mcp:
          imports:
            local:
              - url: https://z.example/mcp
              - url: https://a.example/mcp
    "#};
    let (app, _dir) = load_app(source, &selector("local", &[]));
    assert_eq!(
        app.mcp_imports(&EnvironmentName("local".into()))
            .unwrap()
            .iter()
            .map(|import| import.import.url.as_str())
            .collect::<Vec<_>>(),
        ["https://z.example/mcp", "https://a.example/mcp"]
    );

    let dir = tempfile::tempdir().unwrap();
    let apps = vec![
        app_raw::ApplicationWithSource::from_yaml_string(dir.path().join("golem.yaml"), source)
            .unwrap(),
        app_raw::ApplicationWithSource::from_yaml_string(
            dir.path().join("included.yaml"),
            "mcp:\n  imports:\n    local: []\n",
        )
        .unwrap(),
    ];
    let preload = Application::preload_from_raw_apps(&apps)
        .into_product()
        .0
        .unwrap();
    let (_, _, errors) = Application::from_raw_apps(
        dir.path().to_path_buf(),
        preload.application_name,
        preload.environments,
        preload.local_server,
        selector("local", &[]),
        apps,
    )
    .into_product();
    assert!(
        errors.iter().any(|error| error.contains("mcp.imports")),
        "{errors:?}"
    );

    let duplicate_names = source.replace("- url:", "- name: same\n        url:");
    let apps = vec![
        app_raw::ApplicationWithSource::from_yaml_string(
            dir.path().join("golem.yaml"),
            &duplicate_names,
        )
        .unwrap(),
    ];
    let preload = Application::preload_from_raw_apps(&apps)
        .into_product()
        .0
        .unwrap();
    let (_, _, errors) = Application::from_raw_apps(
        dir.path().to_path_buf(),
        preload.application_name,
        preload.environments,
        preload.local_server,
        selector("local", &[]),
        apps,
    )
    .into_product();
    assert!(
        errors
            .iter()
            .any(|error| error.contains("Duplicate MCP import name 'same'")),
        "{errors:?}"
    );
}

#[test]
fn test_component_custom_template_single_is_applied() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local
            componentPresets: debug

        componentTemplates:
          custom-template:
            componentWasm: template-common.wasm
            env:
              KEY: template-common
              TEMPLATE_COMMON_ONLY: template-common
            presets:
              app-env:local:
                componentWasm: template-env.wasm
                env:
                  KEY: template-env
                  TEMPLATE_ENV_ONLY: template-env
              debug:
                componentWasm: template-custom.wasm
                env:
                  KEY: template-custom
                  TEMPLATE_CUSTOM_ONLY: template-custom

        components:
          app:main:
            templates: custom-template
            env:
              COMPONENT_ONLY: component
    "# };

    let (app, app_tmp_dir) = load_app_for_env(source, "local", &["debug"]);

    let component_name = parse_component_name("app:main");
    let component = app.component(&component_name);

    assert_eq!(
        component_applied_layers_trace(&component),
        vec![
            "custom-template".to_string(),
            "custom-template[app-env:local]".to_string(),
            "custom-template[debug]".to_string(),
            "app:main".to_string(),
        ]
    );
    assert_eq!(
        component.wasm(),
        app_tmp_dir.path().join("template-custom.wasm")
    );
    assert_eq!(
        component.env().get("KEY").cloned(),
        Some("template-custom".to_string())
    );
    assert_eq!(
        component.env().get("TEMPLATE_COMMON_ONLY").cloned(),
        Some("template-common".to_string())
    );
    assert_eq!(
        component.env().get("TEMPLATE_ENV_ONLY").cloned(),
        Some("template-env".to_string())
    );
    assert_eq!(
        component.env().get("TEMPLATE_CUSTOM_ONLY").cloned(),
        Some("template-custom".to_string())
    );
    assert_eq!(
        component.env().get("COMPONENT_ONLY").cloned(),
        Some("component".to_string())
    );
}

#[test]
fn test_component_custom_template_multiple_are_applied_in_order() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local
            componentPresets: debug

        componentTemplates:
          template-a:
            componentWasm: template-a-common.wasm
            env:
              KEY: template-a-common
            presets:
              app-env:local:
                componentWasm: template-a-env.wasm
                env:
                  KEY: template-a-env
              debug:
                componentWasm: template-a-custom.wasm
                env:
                  KEY: template-a-custom
                  A_ONLY: template-a-custom
          template-b:
            componentWasm: template-b-common.wasm
            env:
              KEY: template-b-common
            presets:
              app-env:local:
                componentWasm: template-b-env.wasm
                env:
                  KEY: template-b-env
              debug:
                componentWasm: template-b-custom.wasm
                env:
                  KEY: template-b-custom
                  B_ONLY: template-b-custom

        components:
          app:main:
            templates: [template-a, template-b]
    "# };

    let (app, app_tmp_dir) = load_app_for_env(source, "local", &["debug"]);

    let component_name = parse_component_name("app:main");
    let component = app.component(&component_name);

    assert_eq!(
        component.wasm(),
        app_tmp_dir.path().join("template-b-custom.wasm")
    );
    assert_eq!(
        component.env().get("KEY").cloned(),
        Some("template-b-custom".to_string())
    );
    assert_eq!(
        component.env().get("A_ONLY").cloned(),
        Some("template-a-custom".to_string())
    );
    assert_eq!(
        component.env().get("B_ONLY").cloned(),
        Some("template-b-custom".to_string())
    );
    assert_eq!(
        component_applied_layers_trace(&component),
        vec![
            "template-a".to_string(),
            "template-a[app-env:local]".to_string(),
            "template-a[debug]".to_string(),
            "template-b".to_string(),
            "template-b[app-env:local]".to_string(),
            "template-b[debug]".to_string(),
            "app:main".to_string(),
        ]
    );
}

#[test]
fn test_component_guest_language_comes_from_templates() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        componentTemplates:
          base:
            guestLanguage: ts
            componentWasm: base.wasm
          derived:
            templates: base
          same-language:
            guestLanguage: ts
          rust-helpers:
            componentWasm: helpers.wasm

        components:
          app:direct:
            templates: base
          app:inherited:
            templates: derived
          app:same-language-twice:
            templates: [base, same-language]
          app:no-language:
            templates: rust-helpers
    "# };

    let (app, _app_tmp_dir) = load_app_for_env(source, "local", &[]);

    for (component_name, expected) in [
        ("app:direct", Some(GuestLanguage::TypeScript)),
        ("app:inherited", Some(GuestLanguage::TypeScript)),
        ("app:same-language-twice", Some(GuestLanguage::TypeScript)),
        ("app:no-language", None),
    ] {
        let component_name = parse_component_name(component_name);
        assert_eq!(
            app.component(&component_name).guest_language(),
            expected,
            "{component_name}"
        );
    }
}

#[test]
fn test_component_templates_with_conflicting_guest_languages_are_rejected() {
    let errors = load_app_errors(indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        componentTemplates:
          ts-template:
            guestLanguage: ts
            componentWasm: main.wasm
          rust-template:
            guestLanguage: rust

        components:
          app:main:
            templates: [ts-template, rust-template]
    "# });

    assert_eq!(errors.len(), 1, "unexpected errors: {errors:#?}");
    assert!(
        errors[0].contains("Conflicting guest languages"),
        "unexpected error: {}",
        errors[0]
    );
    assert!(errors[0].contains("template:rust-template:common"));
    assert!(errors[0].contains("template:ts-template:common"));
}

#[test]
fn test_component_templates_with_shared_parent_are_rejected() {
    let errors = load_app_errors(indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        componentTemplates:
          base:
            componentWasm: base.wasm
          template-a:
            templates: base
          template-b:
            templates: base

        components:
          app:main:
            templates: [template-a, template-b]
    "# });

    assert_eq!(errors.len(), 1, "unexpected errors: {errors:#?}");
    assert!(
        errors[0].contains(
            "Template base is inherited by app:main through multiple paths: \
             template-a -> base and template-b -> base"
        ),
        "unexpected error: {}",
        errors[0]
    );
}

#[test]
fn test_agent_templates_with_shared_parent_are_rejected() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        componentTemplates:
          base:
            env:
              BASE: base
          derived:
            templates: base

        components:
          app:main:
            componentWasm: main.wasm

        agents:
          FooAgent:
            templates: [base, derived]
    "# };

    let (app, _tmp_dir) = load_app_for_env(source, "local", &[]);
    let err = resolve_agents_for(&app, "app:main", "FooAgent").unwrap_err();
    let err = strip_ansi_escapes::strip_str(format!("{err:#}"));

    assert!(
        err.contains(
            "Template base is inherited by agent FooAgent through multiple paths: \
             base and derived -> base"
        ),
        "unexpected error: {err:#}"
    );
}

#[test]
fn test_tool_templates_with_shared_parent_are_rejected() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        componentTemplates:
          base:
            env:
              BASE: base
          derived:
            templates: base

        components:
          app:main:
            componentWasm: main.wasm

        tools:
          grep:
            templates: [base, derived]
    "# };

    let (app, _tmp_dir) = load_app_for_env(source, "local", &[]);
    let err = app
        .resolve_tool_provision(
            &ToolName::try_from("grep").unwrap(),
            &parse_component_name("app:main"),
        )
        .unwrap_err();
    let err = strip_ansi_escapes::strip_str(format!("{err:#}"));

    assert!(
        err.contains(
            "Template base is inherited by tool grep through multiple paths: \
             base and derived -> base"
        ),
        "unexpected error: {err:#}"
    );
}

#[test]
fn test_root_level_agents_are_accepted() {
    let source = indoc! { r#"
        app: hello-app

        agents:
          test-agent:
            config:
              a: 1

        components:
          app:main:
            componentWasm: dummy-component.wasm
    "# };

    let result = app_raw::Application::from_yaml_str(source);
    assert!(result.is_ok(), "{:?}", result.err());
}

#[test]
fn bridge_sdk_output_dir_is_base_for_per_agent_external_targets() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        components:
          app:main:
            componentWasm: dummy-component.wasm

        bridge:
          rust:
            external:
              agents:
                - AlphaAgent
                - BetaAgent
              outputDir: bridge-sdk/rust
    "# };

    let (app, app_tmp_dir) = load_app_for_env(source, "local", &[]);
    let alpha_agent = parse_agent_type_name("AlphaAgent");
    let beta_agent = parse_agent_type_name("BetaAgent");

    assert_eq!(
        app.bridge_sdk_dir(
            &alpha_agent,
            crate::model::language::GuestLanguage::Rust,
            BridgeMode::External
        ),
        app_tmp_dir
            .path()
            .join("bridge-sdk/rust")
            .join(bridge_client_directory_name(
                &alpha_agent,
                BridgeMode::External
            ))
    );
    assert_eq!(
        app.bridge_sdk_dir(
            &beta_agent,
            crate::model::language::GuestLanguage::Rust,
            BridgeMode::External
        ),
        app_tmp_dir
            .path()
            .join("bridge-sdk/rust")
            .join(bridge_client_directory_name(
                &beta_agent,
                BridgeMode::External
            ))
    );
}

#[test]
fn bridge_sdk_output_dir_is_mode_separated_for_guest_targets() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        components:
          app:main:
            componentWasm: dummy-component.wasm

        bridge:
          rust:
            external:
              agents:
                - AlphaAgent
            internal:
              agents:
                - AlphaAgent
    "# };

    let (app, _app_tmp_dir) = load_app_for_env(source, "local", &[]);
    let alpha_agent = parse_agent_type_name("AlphaAgent");

    assert_eq!(
        app.bridge_sdk_dir(
            &alpha_agent,
            crate::model::language::GuestLanguage::Rust,
            BridgeMode::External
        ),
        app.temp_dir()
            .join("bridge-sdk")
            .join("rust")
            .join(bridge_client_directory_name(
                &alpha_agent,
                BridgeMode::External
            ))
    );
    assert_eq!(
        app.bridge_sdk_dir(
            &alpha_agent,
            crate::model::language::GuestLanguage::Rust,
            BridgeMode::Guest
        ),
        app.temp_dir()
            .join("bridge-sdk")
            .join("rust")
            .join("internal")
            .join(bridge_client_directory_name(
                &alpha_agent,
                BridgeMode::Guest
            ))
    );
}

#[test]
fn bridge_sdk_output_dir_uses_guest_output_dir_as_per_agent_base() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        components:
          app:main:
            componentWasm: dummy-component.wasm

        bridge:
          rust:
            internal:
              agents:
                - AlphaAgent
              outputDir: bridge-sdk/rust-guest
    "# };

    let (app, app_tmp_dir) = load_app_for_env(source, "local", &[]);
    let alpha_agent = parse_agent_type_name("AlphaAgent");

    assert_eq!(
        app.bridge_sdk_dir(
            &alpha_agent,
            crate::model::language::GuestLanguage::Rust,
            BridgeMode::Guest
        ),
        app_tmp_dir
            .path()
            .join("bridge-sdk/rust-guest")
            .join(bridge_client_directory_name(
                &alpha_agent,
                BridgeMode::Guest
            ))
    );
}

#[test]
fn bridge_sdk_guest_tools_are_accepted_and_use_tool_bridge_dir() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        components:
          app:main:
            componentWasm: dummy-component.wasm

        bridge:
          rust:
            internal:
              tools:
                - MyTool
              outputDir: bridge-sdk/rust-guest
    "# };

    let (app, app_tmp_dir) = load_app_for_env(source, "local", &[]);

    assert_eq!(
        app.tool_bridge_sdk_dir("MyTool", crate::model::language::GuestLanguage::Rust),
        app_tmp_dir.path().join("bridge-sdk/rust-guest").join(
            crate::bridge_gen::tool_bridge_client_directory_name("MyTool")
        )
    );

    let used_modes = app.bridge_sdks().for_all_used_modes().collect::<Vec<_>>();
    assert_eq!(used_modes.len(), 1);
    assert_eq!(used_modes[0].0, crate::model::language::GuestLanguage::Rust);
    assert_eq!(used_modes[0].1, BridgeMode::Guest);
}

#[test]
fn rust_bridge_configuration_requires_agents_for_both_modes() {
    for mode in ["external", "internal"] {
        let errors = load_app_errors(&format!(
            r#"
app: configured-{mode}
environments:
  local:
    server: local
components:
  app:main:
    componentWasm: main.wasm
bridge:
  rust:
    {mode}:
      additionalDerives: [".*=Clone"]
"#,
        ));
        assert!(
            errors
                .iter()
                .any(|error| error.contains("require an agent selection")),
            "{mode}: {errors:#?}"
        );
    }
}

#[test]
fn rust_bridge_manifest_is_normalized_during_application_ingestion() {
    let (app, app_tmp_dir) = load_app_for_env(
        indoc! {r#"
            app: normalized-rust-bridge
            environments:
              local:
                server: local
            components:
              app:main:
                componentWasm: main.wasm
            bridge:
              rust:
                external:
                  agents: [Counter]
                  outputDir: generated/rust
                  additionalDerives: ["^Counter=Eq"]
                  additionalDependencies:
                    custom-derive: { path: derive-fixture }
        "#},
        "local",
        &[],
    );
    let targets = app
        .bridge_sdks()
        .get(GuestLanguage::Rust, BridgeMode::External)
        .unwrap();
    let expected_output_dir = app_tmp_dir.path().join("generated/rust");

    assert_eq!(
        targets.output_dir.as_deref(),
        Some(expected_output_dir.as_path())
    );
    let config = serde_json::to_string(targets.generator_config.rust().unwrap()).unwrap();
    assert!(config.contains("^Counter"), "{config}");
    let expected_dependency = app_tmp_dir
        .path()
        .join("derive-fixture")
        .to_string_lossy()
        .into_owned();
    assert!(config.contains(&expected_dependency), "{config}");
}

#[test]
fn output_only_bridge_entry_is_retained_as_a_custom_generation_default() {
    let (app, app_tmp_dir) = load_app_for_env(
        indoc! {r#"
            app: output-only-rust-bridge
            environments:
              local:
                server: local
            components:
              app:main:
                componentWasm: main.wasm
            bridge:
              rust:
                external:
                  outputDir: generated/rust
        "#},
        "local",
        &[],
    );
    let targets = app
        .bridge_sdks()
        .get(GuestLanguage::Rust, BridgeMode::External)
        .unwrap();
    let expected_output_dir = app_tmp_dir.path().join("generated/rust");
    assert_eq!(
        targets.output_dir.as_deref(),
        Some(expected_output_dir.as_path())
    );
    assert_eq!(app.bridge_sdks().for_all_used_modes().count(), 0);

    let agent_name = AgentTypeName("ShoppingCart".into());
    assert_eq!(
        app.bridge_sdk_dir(&agent_name, GuestLanguage::Rust, BridgeMode::External),
        expected_output_dir.join(bridge_client_directory_name(
            &agent_name,
            BridgeMode::External,
        ))
    );
}

#[test]
fn moonbit_bridge_sdk_guest_tools_are_accepted_and_use_tool_bridge_dir() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        components:
          app:main:
            componentWasm: dummy-component.wasm

        bridge:
          moonbit:
            internal:
              tools:
                - MyTool
              outputDir: bridge-sdk/moonbit-guest
    "# };

    let (app, app_tmp_dir) = load_app_for_env(source, "local", &[]);

    assert_eq!(
        app.tool_bridge_sdk_dir("MyTool", crate::model::language::GuestLanguage::MoonBit),
        app_tmp_dir.path().join("bridge-sdk/moonbit-guest").join(
            crate::bridge_gen::tool_bridge_client_directory_name("MyTool")
        )
    );

    let used_modes = app.bridge_sdks().for_all_used_modes().collect::<Vec<_>>();
    assert_eq!(used_modes.len(), 1);
    assert_eq!(
        used_modes[0].0,
        crate::model::language::GuestLanguage::MoonBit
    );
    assert_eq!(used_modes[0].1, BridgeMode::Guest);
}

#[test]
fn component_dependencies_are_agent_and_tool_guest_bridge_targets() {
    let source = indoc! { r#"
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
                - app:provider/ShoppingCart
              tools:
                - component: app:provider
                  name: grep
    "# };

    let (app, _app_tmp_dir) = load_app_for_env(source, "local", &[]);
    let component_name = parse_component_name("app:main");
    let component = app.component(&component_name);
    let dependencies = &component.properties().dependencies;

    assert_eq!(
        dependencies,
        &vec![
            ComponentDependency::Agent {
                component_name: parse_component_name("app:provider"),
                agent_type_name: parse_agent_type_name("ShoppingCart"),
            },
            ComponentDependency::Tool {
                source: SubjectSource::Local {
                    component_name: parse_component_name("app:provider"),
                },
                tool_name: ToolName::try_from("grep").unwrap(),
            },
        ]
    );
}

#[test]
fn remote_release_manifest_sources_parse_canonically() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        toolReleases:
          local:
            local-tool: {}

        components:
          app:provider:
            componentWasm: provider.wasm
          app:consumer:
            componentWasm: consumer.wasm
            dependencies:
              tools:
                - pinned-tool
                - remote-tool

        tools:
          local-tool:
            component: app:provider
          pinned-tool:
            release:
              releaseId: 00000000-0000-0000-0000-000000000001
          remote-tool:
            release:
              account: publisher@example.com
              name: remote-tool
              version: 1.2.3

        bridge:
          rust:
            internal:
              tools:
                - local-tool
                - pinned-tool
    "# };

    let (app, _) = load_app_for_env(source, "local", &[]);
    assert_eq!(
        app.selected_published_tools().collect::<Vec<_>>(),
        ["local-tool"]
    );
    assert_eq!(app.remote_release_references().count(), 2);
    assert!(app.requires_remote_release_bridge_metadata());

    let component_name = parse_component_name("app:consumer");
    let component = app.component(&component_name);
    let dependencies = &component.properties().dependencies;
    assert!(matches!(
        &dependencies[0],
        ComponentDependency::Tool {
            source: SubjectSource::RemoteRelease,
            tool_name,
        } if tool_name.as_str() == "pinned-tool"
    ));
    assert!(matches!(
        &dependencies[1],
        ComponentDependency::Tool {
            source: SubjectSource::RemoteRelease,
            tool_name,
        } if tool_name.as_str() == "remote-tool"
    ));
}

#[test]
fn environment_tool_dependencies_keep_declared_sources_and_resolve_only_for_selected_builds() {
    let source = indoc! {r#"
        app: imported-tools
        environments:
          local:
            server: local
        components:
          app:provider:
            componentWasm: provider.wasm
          app:consumer:
            componentWasm: consumer.wasm
            dependencies:
              tools: [native-tool, released-tool, imported-tool]
        tools:
          native-tool:
            component: app:provider
          released-tool:
            release:
              account: publisher@example.com
              name: released-tool
              version: 1.0.0
    "#};
    let (app, _dir) = load_app_for_env(source, "local", &[]);
    let consumer = parse_component_name("app:consumer");
    let provider = parse_component_name("app:provider");
    let component = app.component(&consumer);
    let dependencies = &component.properties().dependencies;
    assert!(matches!(
        &dependencies[0],
        ComponentDependency::Tool {
            source: SubjectSource::Local { .. },
            ..
        }
    ));
    assert!(matches!(
        &dependencies[1],
        ComponentDependency::Tool {
            source: SubjectSource::RemoteRelease,
            ..
        }
    ));
    assert!(
        matches!(&dependencies[2], ComponentDependency::Tool { source: SubjectSource::EnvironmentTool, tool_name } if tool_name.as_str() == "imported-tool")
    );
    assert!(app.requires_environment_tool_bridge_metadata(&BTreeSet::from([consumer]), true));
    assert!(
        !app.requires_environment_tool_bridge_metadata(&BTreeSet::from([provider.clone()]), true)
    );
    let (wildcard, _dir) = load_app_for_env(
        &format!("{source}\nbridge:\n  rust:\n    internal:\n      tools: ['*']\n"),
        "local",
        &[],
    );
    assert!(
        wildcard
            .requires_environment_tool_bridge_metadata(&BTreeSet::from([provider.clone()]), true)
    );
    assert!(
        !wildcard.requires_environment_tool_bridge_metadata(&BTreeSet::from([provider]), false)
    );
}

#[test]
fn environment_tool_metadata_demand_follows_transitive_local_dependencies() {
    let (app, _dir) = load_app_for_env(
        indoc! {r#"
            app: transitive-environment-tool
            environments:
              local:
                server: local
            components:
              app:provider:
                componentWasm: provider.wasm
                dependencies:
                  tools:
                    - ambient-tool
              app:consumer:
                componentWasm: consumer.wasm
                dependencies:
                  tools:
                    - local-tool
            tools:
              local-tool:
                component: app:provider
        "#},
        "local",
        &[],
    );

    assert!(app.requires_environment_tool_bridge_metadata(
        &BTreeSet::from([ComponentName("app:consumer".to_string())]),
        false
    ));
}

#[test]
fn explicit_local_tool_names_are_not_environment_requests() {
    let (app, _dir) = load_app_for_env(
        indoc! {r#"
            app: local-tool-request
            environments:
              local:
                server: local
            components:
              app:provider:
                componentWasm: provider.wasm
              app:consumer:
                componentWasm: consumer.wasm
                dependencies:
                  tools:
                    - component: app:provider
                      name: grep
            bridge:
              rust:
                internal:
                  tools: [grep]
        "#},
        "local",
        &[],
    );

    assert_eq!(
        app.known_application_tool_names(),
        BTreeSet::from(["grep".to_string()])
    );
    assert_eq!(
        app.environment_tool_bridge_requests(
            &BTreeSet::from([ComponentName("app:consumer".to_string())]),
            true,
        ),
        EnvironmentToolBridgeRequests::default()
    );
}

#[test]
fn typescript_guest_bridge_mode_is_accepted() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        components:
          app:main:
            componentWasm: dummy-component.wasm

        bridge:
          ts:
            internal:
              agents: SomeAgent
    "# };

    let tmp_dir = tempfile::tempdir().unwrap();
    let golem_yaml_path = tmp_dir.path().join("golem.yaml");
    fs::write(&golem_yaml_path, source).unwrap();
    let raw_apps = vec![app_raw::ApplicationWithSource::from_yaml_file(&golem_yaml_path).unwrap()];
    let (preload, warns, errors) = Application::preload_from_raw_apps(&raw_apps).into_product();
    assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
    assert!(errors.is_empty(), "\n{}", errors.join("\n\n"));
    let Some(ApplicationPreload {
        application_name,
        environments,
        local_server,
        version: _,
    }) = preload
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
    assert!(errors.is_empty(), "\n{}", errors.join("\n\n"));
}

#[test]
fn scala_guest_bridge_mode_is_accepted() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        components:
          app:main:
            componentWasm: dummy-component.wasm

        bridge:
          scala:
            internal:
              agents: SomeAgent
              outputDir: bridge/scala-guest
    "# };

    let (app, app_tmp_dir) = load_app_for_env(source, "local", &[]);

    let agent_type_name = parse_agent_type_name("SomeAgent");
    assert_eq!(
        app.bridge_sdk_dir(
            &agent_type_name,
            crate::model::language::GuestLanguage::Scala,
            BridgeMode::Guest
        ),
        app_tmp_dir
            .path()
            .join("bridge/scala-guest")
            .join(bridge_client_directory_name(
                &agent_type_name,
                BridgeMode::Guest
            ))
    );
}

#[test]
fn typescript_guest_bridge_config_without_agents_is_accepted() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local

        components:
          app:main:
            componentWasm: dummy-component.wasm

        bridge:
          ts:
            external:
              agents: ExternalAgent
              outputDir: bridge/ts
            internal:
              outputDir: bridge/ts-guest
    "# };

    let tmp_dir = tempfile::tempdir().unwrap();
    let golem_yaml_path = tmp_dir.path().join("golem.yaml");
    fs::write(&golem_yaml_path, source).unwrap();
    let raw_apps = vec![app_raw::ApplicationWithSource::from_yaml_file(&golem_yaml_path).unwrap()];
    let (preload, warns, errors) = Application::preload_from_raw_apps(&raw_apps).into_product();
    assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
    assert!(errors.is_empty(), "\n{}", errors.join("\n\n"));
    let Some(ApplicationPreload {
        application_name,
        environments,
        local_server,
        version: _,
    }) = preload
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
    assert!(errors.is_empty(), "\n{}", errors.join("\n\n"));
}

/// The layers that can set `initialCard` for the agent `test-agent` of `app:main`, from the
/// least to the most specific.
const INITIAL_CARD_LEVELS: [&str; 6] = [
    "component-template",
    "component",
    "component-preset",
    "agent-template",
    "agent",
    "agent-preset",
];

fn initial_card_of_level(level: &str) -> app_raw::ManifestInitialCard {
    app_raw::ManifestInitialCard {
        lower_bound: app_raw::ManifestInitialCardBound {
            positive: vec![format!("env(?agent) @ ?agent : read : FROM_{level}")],
            negative: vec![],
        },
        upper_bound: app_raw::ManifestInitialCardBound::default(),
    }
}

/// A manifest where each layer in `levels_with_card` sets an `initialCard` that names the
/// layer. Every layer also sets `config`, so that no layer is empty.
fn initial_card_cascade_manifest(levels_with_card: &[&str]) -> String {
    let layer = |level: &str| {
        let card = if levels_with_card.contains(&level) {
            format!(
                r#"initialCard: {{ lowerBound: {{ positive: ["env(?agent) @ ?agent : read : FROM_{level}"] }} }}"#
            )
        } else {
            String::new()
        };
        format!("config: {{ from: {level} }}\n{card}")
    };
    let indented = |level: &str, indent: usize| {
        layer(level)
            .lines()
            .map(|line| format!("{}{line}", " ".repeat(indent)))
            .join("\n")
    };
    format!(
        "app: hello-app\n\
         environments:\n  local:\n    server: local\n    componentPresets: debug\n\
         componentTemplates:\n  component-template:\n{}\n  agent-template:\n{}\n\
         components:\n  app:main:\n    templates: component-template\n    componentWasm: dummy-component.wasm\n{}\n    presets:\n      debug:\n{}\n\
         agents:\n  test-agent:\n    templates: agent-template\n{}\n    presets:\n      debug:\n{}\n",
        indented("component-template", 4),
        indented("agent-template", 4),
        indented("component", 4),
        indented("component-preset", 8),
        indented("agent", 4),
        indented("agent-preset", 8),
    )
}

/// The card that `app:main` and `test-agent` resolve to.
fn resolved_initial_cards(
    levels_with_card: &[&str],
) -> (
    Option<app_raw::ManifestInitialCard>,
    Option<app_raw::ManifestInitialCard>,
) {
    let (app, _app_tmp_dir) = load_app_for_env(
        &initial_card_cascade_manifest(levels_with_card),
        "local",
        &["debug"],
    );
    let component_name = parse_component_name("app:main");
    let component_card = app.component(&component_name).initial_card().cloned();
    let agent_card = with_resolved_agent(&app, "app:main", "test-agent", |agent| {
        agent.initial_card().cloned()
    });
    (component_card, agent_card)
}

#[test]
fn test_initial_card_of_the_most_specific_layer_replaces_the_inherited_card() {
    for (index, level) in INITIAL_CARD_LEVELS.iter().enumerate() {
        let (component_card, agent_card) = resolved_initial_cards(&INITIAL_CARD_LEVELS[..=index]);
        let component_level = INITIAL_CARD_LEVELS[index.min(2)];

        assert_eq!(
            agent_card,
            Some(initial_card_of_level(level)),
            "the agent card set on {level} must replace the cards of the layers above it"
        );
        assert_eq!(
            component_card,
            Some(initial_card_of_level(component_level)),
            "the component must have the card of {component_level}"
        );
    }
}

#[test]
fn test_initial_card_set_on_one_layer_reaches_the_agent() {
    for (index, level) in INITIAL_CARD_LEVELS.iter().enumerate() {
        let (component_card, agent_card) = resolved_initial_cards(&[level]);

        assert_eq!(
            agent_card,
            Some(initial_card_of_level(level)),
            "a card set only on {level} must reach the agent"
        );
        assert_eq!(
            component_card,
            (index <= 2).then(|| initial_card_of_level(level)),
            "a card set only on {level} reaches the component only from a component layer"
        );
    }
}

#[test]
fn test_initial_card_is_absent_when_no_layer_sets_it() {
    assert_eq!(resolved_initial_cards(&[]), (None, None));
}

#[test]
fn test_initial_card_trace_names_the_layer_that_set_the_card() {
    let expected_agent_layers = [
        (
            AgentLayerId::Component(parse_component_name("app:main")),
            None,
        ),
        (
            AgentLayerId::Component(parse_component_name("app:main")),
            None,
        ),
        (
            AgentLayerId::Component(parse_component_name("app:main")),
            None,
        ),
        (
            AgentLayerId::AgentTemplate(
                parse_agent_type_name("test-agent"),
                "agent-template".to_string(),
            ),
            None,
        ),
        (
            AgentLayerId::AgentCommon(parse_agent_type_name("test-agent")),
            None,
        ),
        (
            AgentLayerId::AgentCustomPresets(parse_agent_type_name("test-agent")),
            Some("debug".to_string()),
        ),
    ];
    let expected_component_layers = [
        (
            ComponentLayerId::TemplateCommon("component-template".to_string()),
            None,
        ),
        (
            ComponentLayerId::ComponentCommon(parse_component_name("app:main")),
            None,
        ),
        (
            ComponentLayerId::ComponentCustomPresets(parse_component_name("app:main")),
            Some("debug".to_string()),
        ),
    ];

    for (index, level) in INITIAL_CARD_LEVELS.iter().enumerate() {
        let (app, _app_tmp_dir) = load_app_for_env(
            &initial_card_cascade_manifest(&[level]),
            "local",
            &["debug"],
        );

        let agent_overrides = with_resolved_agent(&app, "app:main", "test-agent", |agent| {
            agent
                .layer_properties()
                .with_compacted_traces()
                .initial_card
                .trace()
                .iter()
                .map(|elem| match elem {
                    OptionalPropertyTraceElem::Override { id, selection, .. } => {
                        (id.clone(), selection.clone())
                    }
                    OptionalPropertyTraceElem::Skip { .. } => unreachable!(),
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(
            agent_overrides,
            vec![expected_agent_layers[index].clone()],
            "agent trace of a card set on {level}"
        );

        let component_name = parse_component_name("app:main");
        let component_overrides = app
            .component(&component_name)
            .layer_properties()
            .with_compacted_traces()
            .initial_card
            .trace()
            .iter()
            .map(|elem| match elem {
                OptionalPropertyTraceElem::Override { id, selection, .. } => {
                    (id.clone(), selection.clone())
                }
                OptionalPropertyTraceElem::Skip { .. } => unreachable!(),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            component_overrides,
            expected_component_layers
                .get(index)
                .cloned()
                .into_iter()
                .collect::<Vec<_>>(),
            "component trace of a card set on {level}"
        );
    }
}

#[test]
fn test_agent_custom_template_single_is_applied() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local
            componentPresets: debug

        componentTemplates:
          template-for-agent:
            config:
              source: template-common
              templateCommonOnly: true
            presets:
              app-env:local:
                config:
                  source: template-env
                  templateEnvOnly: true
              debug:
                config:
                  source: template-custom
                  templateCustomOnly: true

        components:
          app:main:
            componentWasm: dummy-component.wasm

        agents:
          test-agent:
            templates: template-for-agent
    "# };

    let (app, _app_tmp_dir) = load_app_for_env(source, "local", &["debug"]);

    with_resolved_agent(&app, "app:main", "test-agent", |agent| {
        assert_eq!(
            agent.config().cloned(),
            Some(json!({
                "source": "template-custom",
                "templateCommonOnly": true,
                "templateEnvOnly": true,
                "templateCustomOnly": true
            }))
        );
        assert_eq!(
            agent_applied_layers_trace(agent),
            vec![
                "component:app:main".to_string(),
                "agent:test-agent:template:template-for-agent".to_string(),
                "agent:test-agent:common".to_string(),
            ]
        );
    });
}

#[test]
fn test_agent_custom_template_multiple_are_applied_in_order() {
    let source = indoc! { r#"
        app: hello-app

        environments:
          local:
            server: local
            componentPresets: debug

        componentTemplates:
          template-a:
            config:
              from: template-a-common
              fromACommon: true
            presets:
              app-env:local:
                config:
                  from: template-a-env
                  fromAEnv: true
              debug:
                config:
                  from: template-a-custom
                  fromACustom: true
          template-b:
            config:
              from: template-b-common
              fromBCommon: true
            presets:
              app-env:local:
                config:
                  from: template-b-env
                  fromBEnv: true
              debug:
                config:
                  from: template-b-custom
                  fromBCustom: true

        components:
          app:main:
            componentWasm: dummy-component.wasm

        agents:
          test-agent:
            templates: [template-a, template-b]
    "# };

    let (app, _app_tmp_dir) = load_app_for_env(source, "local", &["debug"]);

    with_resolved_agent(&app, "app:main", "test-agent", |agent| {
        assert_eq!(
            agent.config().cloned(),
            Some(json!({
                "from": "template-b-custom",
                "fromACommon": true,
                "fromAEnv": true,
                "fromACustom": true,
                "fromBCommon": true,
                "fromBEnv": true,
                "fromBCustom": true
            }))
        );
        assert_eq!(
            agent_applied_layers_trace(agent),
            vec![
                "component:app:main".to_string(),
                "agent:test-agent:template:template-a".to_string(),
                "agent:test-agent:template:template-b".to_string(),
                "agent:test-agent:common".to_string(),
            ]
        );
    });
}

fn component_applied_layers_trace(component: &crate::model::app::Component<'_>) -> Vec<String> {
    component
        .applied_layers()
        .iter()
        .map(|(id, selection)| match selection {
            Some(selection) => format!("{}[{selection}]", id.name()),
            None => id.name().to_string(),
        })
        .collect()
}

fn agent_applied_layers_trace(agent: crate::model::app::Agent<'_>) -> Vec<String> {
    agent
        .applied_layers()
        .iter()
        .map(|(id, selection)| match selection {
            Some(selection) => format!("{}[{selection}]", id.name()),
            None => id.name(),
        })
        .collect()
}

fn selector(environment: &str, presets: &[&str]) -> ComponentPresetSelector {
    ComponentPresetSelector {
        environment: environment.parse().unwrap(),
        presets: presets
            .iter()
            .map(|preset| preset.parse().unwrap())
            .collect(),
    }
}

fn parse_component_name(name: &str) -> ComponentName {
    name.parse().unwrap()
}

fn parse_agent_type_name(name: &str) -> AgentTypeName {
    name.parse().unwrap()
}

fn load_app_for_env(source: &str, environment: &str, presets: &[&str]) -> (Application, TempDir) {
    load_app(source, &selector(environment, presets))
}

fn load_app_errors(source: &str) -> Vec<String> {
    load_app_errors_with_selector(source, &selector("local", &[]))
}

fn load_app_errors_with_selector(source: &str, selector: &ComponentPresetSelector) -> Vec<String> {
    let tmp_dir = tempfile::tempdir().unwrap();

    let golem_yaml_path = tmp_dir.path().join("golem.yaml");
    fs::write(&golem_yaml_path, source).unwrap();

    let raw_app = app_raw::ApplicationWithSource::from_yaml_file(&golem_yaml_path).unwrap();
    let raw_apps = vec![raw_app];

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
        selector.clone(),
        raw_apps,
    )
    .into_product();
    assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
    errors
        .into_iter()
        .map(strip_ansi_escapes::strip_str)
        .collect()
}

fn with_resolved_agent<T>(
    app: &Application,
    component_name_str: &str,
    agent_type_name_str: &str,
    test_fn: impl FnOnce(crate::model::app::Agent<'_>) -> T,
) -> T {
    let agent_type_name = parse_agent_type_name(agent_type_name_str);
    let resolved_agents = resolve_agents_for(app, component_name_str, agent_type_name_str)
        .unwrap_or_else(|err| {
            panic!("Failed to resolve test agent '{agent_type_name_str}': {err}")
        });
    let agent = resolved_agents.agent(&agent_type_name).unwrap();
    test_fn(agent)
}

fn resolve_agents_for(
    app: &Application,
    component_name_str: &str,
    agent_type_name_str: &str,
) -> anyhow::Result<crate::model::app::Agents> {
    let component_name = parse_component_name(component_name_str);
    let agent_type_name = parse_agent_type_name(agent_type_name_str);
    let mapping = BTreeMap::from([(agent_type_name, component_name)]);
    app.resolve_agents(&mapping)
}

fn load_app(source: &str, selector: &ComponentPresetSelector) -> (Application, TempDir) {
    let tmp_dir = tempfile::tempdir().unwrap();

    let golem_yaml_path = tmp_dir.path().join("golem.yaml");
    fs::write(&golem_yaml_path, source).unwrap();

    let raw_app = app_raw::ApplicationWithSource::from_yaml_file(&golem_yaml_path).unwrap();
    let raw_apps = vec![raw_app];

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

    let (app, warns, errors) = Application::from_raw_apps(
        std::env::current_dir().unwrap(),
        application_name,
        environments,
        local_server,
        selector.clone(),
        raw_apps,
    )
    .into_product();
    assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
    assert!(errors.is_empty(), "\n{}", errors.join("\n\n"));
    (app.unwrap(), tmp_dir)
}

#[test]
fn test_moonbit_build_package_path() {
    fn package_path(component_name: &str, component_dir_rel: &str) -> Option<String> {
        let app_root_dir = PathBuf::from("app-root");
        let component_dir = component_dir_rel
            .split('/')
            .filter(|segment| !segment.is_empty())
            .fold(app_root_dir.clone(), |dir, segment| dir.join(segment));

        ComponentLayerApplyContext::new(
            Some(&ApplicationName("myapp".to_string())),
            Some(ComponentName::try_from(component_name).unwrap()),
            Some(fs::path_to_str(&app_root_dir).unwrap().to_string()),
            Some(
                fs::path_to_str(&app_root_dir.join("golem-temp"))
                    .unwrap()
                    .to_string(),
            ),
            Some(fs::path_to_str(&component_dir).unwrap().to_string()),
            None,
        )
        .template_context()
        .get_attr("moonbitBuildPackagePath")
        .unwrap()
        .as_str()
        .map(str::to_string)
    }

    // Root-level package: moon names the artifact after the module.
    assert_eq!(
        package_path("other-ns:moonbit-main", ""),
        Some("myapp.wasm".to_string())
    );

    // Sub-package: moon names the artifact after the last directory segment,
    // so a single-segment directory repeats it...
    assert_eq!(
        package_path("app-root:moonbit-main", "moonbit-main"),
        Some("moonbit-main/moonbit-main.wasm".to_string())
    );

    // ...but a nested directory must not.
    assert_eq!(
        package_path("app-root:second", "nested/second"),
        Some("nested/second/second.wasm".to_string())
    );
    assert_eq!(
        package_path("app-root:third", "a/b/c/third"),
        Some("a/b/c/third/third.wasm".to_string())
    );
}
