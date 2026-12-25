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

use crate::bridge_gen::fixtures::{
    agent, code_first_snippets_agent_type, def, field, local_config, method,
    multi_agent_wrapper_2_types, multimodal, named_field, ref_to, single_agent_wrapper_types,
    variant_case,
};
use crate::bridge_gen::type_naming::test_type_naming;
use camino::{Utf8Path, Utf8PathBuf};
use golem_cli::bridge_gen::rust::{
    RustBridgeGenerator, RustBridgeGeneratorConfig, RustBridgeMode, RustTypeName,
};
use golem_cli::bridge_gen::{BridgeGenerator, BridgeMode, bridge_client_directory_name};
use golem_cli::model::language::GuestLanguage;
use golem_common::model::agent::{AgentConfigSource, AgentMode, AgentTypeName, Snapshotting};
use golem_common::schema::agent::{
    AgentConfigDeclarationSchema, AgentConstructorSchema, AgentMethodSchema, InputSchema,
    OutputSchema,
};
use golem_common::schema::graph::{SchemaGraph, SchemaTypeDef};
use golem_common::schema::metadata::TypeId;
use golem_common::schema::schema_type::{
    BinaryRestrictions, NumericBound, NumericRestrictions, PermissionCardSpec, TextRestrictions,
};
use golem_common::schema::tool::{
    BoolFlagShape, CommandBody, CommandIndex, CommandNode, CommandTree, Doc, ErrorCase, ErrorKind,
    FlagShape, FlagSpec, Globals, OptionShape, OptionSpec, Positional, Positionals,
    ResultSpec as ToolResultSpec, StreamSpec, TailPositional, Tool,
};
use golem_common::schema::unstructured::{
    unstructured_binary_schema_type, unstructured_text_schema_type,
};
use golem_common::schema::{
    AgentTypeSchema, MetadataEnvelope, NamedField, NamedFieldType, SchemaType,
};
use golem_schema::Empty;
use tempfile::TempDir;
use test_r::{test, test_dep};

#[test]
fn guest_rust_streaming_matrix_compiles_native_producers_and_consumers() {
    let dir = TempDir::new().unwrap();
    let target = Utf8Path::from_path(dir.path())
        .unwrap()
        .join("stream-client");
    let mut agent = crate::bridge_gen::fixtures::guest_streaming_agent_type("rust");
    agent.methods.push(method(
        "tree_items",
        vec![field(
            "items",
            SchemaType::stream(Some(ref_to("StreamTree"))),
        )],
        Some(SchemaType::stream(Some(ref_to("StreamTree")))),
    ));
    let path = SchemaType::path(golem_common::schema::schema_type::PathSpec {
        direction: golem_common::schema::schema_type::PathDirection::InOut,
        kind: golem_common::schema::schema_type::PathKind::Any,
        allowed_mime_types: None,
        allowed_extensions: None,
    });
    agent.methods.push(method(
        "paths",
        vec![field("items", SchemaType::stream(Some(path.clone())))],
        Some(SchemaType::stream(Some(path))),
    ));
    agent.methods.push(method(
        "pairs",
        vec![field(
            "items",
            SchemaType::stream(Some(SchemaType::list(SchemaType::tuple(vec![
                SchemaType::string(),
                SchemaType::u32(),
            ])))),
        )],
        Some(SchemaType::stream(Some(SchemaType::list(
            SchemaType::tuple(vec![SchemaType::string(), SchemaType::u32()]),
        )))),
    ));
    let mut generator =
        RustBridgeGenerator::new_with_mode(agent, &target, true, RustBridgeMode::GuestWasmRpc)
            .unwrap();
    generator.generate().unwrap();
    let path = target.join("src/lib.rs");
    let mut source = std::fs::read_to_string(&path).unwrap();
    assert!(source.contains("golem_rust::agentic::AgentStream<"));
    assert!(source.contains("new_with_wire_codecs"));
    assert!(!source.contains("encode_schema_value"));
    assert!(!source.contains("schema::SchemaValue::"));
    for method in [
        "consume",
        "produce",
        "exchange",
        "forward",
        "nested",
        "recursive",
        "shapes",
        "paths",
        "pairs",
        "tree_items",
    ] {
        assert!(!source.contains(&format!("fn trigger_{method}(")));
        assert!(!source.contains(&format!("fn schedule_{method}(")));
    }
    assert!(source.contains("pub async fn trigger_status("));
    assert!(source.contains("pub async fn schedule_status("));
    assert!(!source.contains("schedule_cancelable"));
    let parsed = syn::parse_file(&source).unwrap();
    let mut factory_count = 0;
    let mut codec_count = 0;
    for item in parsed.items {
        let syn::Item::Fn(factory) = item else {
            continue;
        };
        let name = factory.sig.ident.to_string();
        if !name.starts_with("new_") || !name.contains("_stream") {
            continue;
        }
        factory_count += 1;
        let syn::ReturnType::Type(_, result) = factory.sig.output else {
            panic!("factory result")
        };
        let syn::Type::Tuple(pair) = *result else {
            panic!("writer and reader pair")
        };
        let reader = &pair.elems[1];
        let syn::Type::Path(reader_path) = reader else {
            panic!("AgentStream reader type")
        };
        let syn::PathArguments::AngleBracketed(reader_args) = &reader_path
            .path
            .segments
            .last()
            .expect("AgentStream segment")
            .arguments
        else {
            panic!("AgentStream item type")
        };
        let syn::GenericArgument::Type(item_type) = &reader_args.args[0] else {
            panic!("AgentStream item type")
        };
        let item_type = quote::quote!(#item_type).to_string();
        let reader = quote::quote!(#reader).to_string();
        let codec_test = match name.as_str() {
            "new_string_stream" => Some(("String::from(\"value\")", "StringValue(_)")),
            "new_stream_item_stream" => Some((
                "StreamItem { label: String::from(\"root\"), children: vec![StreamItem { label: String::from(\"child\"), children: vec![] }] }",
                "RecordValue(_)",
            )),
            "new_path_stream" => Some(("String::from(\"value\")", "PathValue(_)")),
            "new_list_stream" => Some((
                "vec![String::from(\"a\"), String::from(\"b\")]",
                "ListValue(_)",
            )),
            "new_fixed_list_stream" => Some((
                "vec![String::from(\"a\"), String::from(\"b\")]",
                "FixedListValue(_)",
            )),
            "new_map_stream" => Some(("vec![(String::from(\"a\"), 1u32)]", "MapValue(_)")),
            "new_list_stream1" => Some(("vec![(String::from(\"a\"), 1u32)]", "ListValue(_)")),
            _ => None,
        };
        if let Some((value, kind)) = codec_test {
            codec_count += 1;
            let syn::Stmt::Expr(syn::Expr::Call(call), _) = &factory.block.stmts[0] else {
                panic!("codec factory call")
            };
            let encode = &call.args[0];
            let decode = &call.args[1];
            let encode = quote::quote!(#encode).to_string();
            let decode = quote::quote!(#decode).to_string();
            source.push_str(&format!(r#"
                #[test]
                fn codec_{name}() {{
                    fn complete<F: std::future::Future>(future: F) -> F::Output {{
                        let mut future = std::pin::pin!(future);
                        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
                        match std::future::Future::poll(future.as_mut(), &mut context) {{
                            std::task::Poll::Ready(value) => value,
                            std::task::Poll::Pending => panic!("pure codec unexpectedly suspended"),
                        }}
                    }}
                    let encode = |value: {item_type}| ({encode})(value);
                    let decode = {decode};
                    let original = {value};
                    let wire = complete(encode(original.clone())).unwrap();
                    assert!(matches!(wire.value_nodes[wire.root as usize], __wire::SchemaValueNode::{kind}));
                    let expected = format!("{{wire:?}}");
                    let actual = complete(encode(decode(wire).unwrap())).unwrap();
                    assert_eq!(format!("{{actual:?}}"), expected);
                    assert!(decode(__wire::SchemaValueTree {{ value_nodes: vec![__wire::SchemaValueNode::BoolValue(false)], root: 0 }}).is_err());
                }}
            "#));
        }
        source.push_str(&format!(
            r#"
            async fn exercise_{name}(mut input: {reader}) -> Result<(), golem_rust::agentic::StreamError> {{
                let (mut writer, output) = {name}();
                if let Some(item) = input.next().await {{
                    writer.write_one(item?).await?;
                }}
                writer.write_all(input.collect().await?).await?;
                drop(writer);
                let original = output.into_schema_stream();
                drop(original);
                Ok(())
            }}
        "#
        ));
    }
    assert!(
        factory_count >= 10,
        "expected distinct schema-bound factories"
    );
    assert_eq!(codec_count, 7);
    std::fs::write(path, source).unwrap();
    cargo_check(&target);
    let output = std::process::Command::new("cargo")
        .args(["test", "--lib"])
        .current_dir(&target)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "generated codec tests failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_rust_streaming_rejects_untyped_stream() {
    let dir = TempDir::new().unwrap();
    let target = Utf8Path::from_path(dir.path()).unwrap();
    let agent = agent(
        "Untyped",
        "rust",
        vec![],
        vec![method("read", vec![], Some(SchemaType::stream(None)))],
        vec![],
        AgentMode::Durable,
    );
    let mut generator =
        RustBridgeGenerator::new_with_mode(agent, target, true, RustBridgeMode::GuestWasmRpc)
            .unwrap();
    let error = generator.generate().unwrap_err();
    assert!(format!("{error:#}").contains("untyped Rust AgentStream"));
}

struct GeneratedPackage {
    #[allow(dead_code)]
    pub dir: TempDir,
}

impl GeneratedPackage {
    pub fn new(agent_type: AgentTypeSchema) -> Self {
        let dir = TempDir::new().unwrap();
        let target_dir = Utf8Path::from_path(dir.path()).unwrap();
        std::fs::remove_dir_all(target_dir).ok();
        generate_and_compile(agent_type, target_dir);
        GeneratedPackage { dir }
    }
}

#[test_dep(scope = PerWorker, tagged_as = "single_agent_wrapper_types_1")]
fn rust_single_agent_wrapper_1() -> GeneratedPackage {
    GeneratedPackage::new(single_agent_wrapper_types()[0].clone())
}

#[test_dep(scope = PerWorker, tagged_as = "multi_agent_wrapper_2_types_1")]
fn rust_multi_agent_wrapper_2_types_1() -> GeneratedPackage {
    GeneratedPackage::new(multi_agent_wrapper_2_types()[0].clone())
}

#[test_dep(scope = PerWorker, tagged_as = "multi_agent_wrapper_2_types_2")]
fn rust_multi_agent_wrapper_2_types_2() -> GeneratedPackage {
    GeneratedPackage::new(multi_agent_wrapper_2_types()[1].clone())
}

#[test_dep(scope = PerWorker, tagged_as = "rust_code_first_snippets_foo_agent")]
fn rust_code_first_snippets_foo_agent() -> GeneratedPackage {
    GeneratedPackage::new(code_first_snippets_agent_type(
        GuestLanguage::Rust,
        "FooAgent",
    ))
}

#[test_dep(scope = PerWorker, tagged_as = "counter_agent")]
fn rust_counter_agent() -> GeneratedPackage {
    GeneratedPackage::new(agent(
        "CounterAgent",
        "rust",
        vec![field("name", SchemaType::string())],
        vec![method("increment", vec![], Some(SchemaType::f64()))],
        vec![],
        AgentMode::Durable,
    ))
}

#[test]
fn bridge_rust_compiles_single_agent_wrapper(
    #[tagged_as("single_agent_wrapper_types_1")] _pkg: &GeneratedPackage,
) {
}

#[test]
fn bridge_rust_compiles_multi_agent_1(
    #[tagged_as("multi_agent_wrapper_2_types_1")] _pkg: &GeneratedPackage,
) {
}

#[test]
fn bridge_rust_compiles_multi_agent_2(
    #[tagged_as("multi_agent_wrapper_2_types_2")] _pkg: &GeneratedPackage,
) {
}

#[test]
fn bridge_rust_compiles_counter_agent(#[tagged_as("counter_agent")] _pkg: &GeneratedPackage) {}

#[test]
fn bridge_rust_compiles_rust_code_first_snippets_foo_agent(
    #[tagged_as("rust_code_first_snippets_foo_agent")] _pkg: &GeneratedPackage,
) {
}

#[test]
fn bridge_rust_ephemeral_agent_has_only_upsert() {
    let dir = TempDir::new().unwrap();
    let target_dir = Utf8Path::from_path(dir.path()).unwrap();
    let mut agent_type = agent(
        "EphemeralConfigAgent",
        "rust",
        vec![field("name", SchemaType::string())],
        vec![method("get", vec![], Some(SchemaType::string()))],
        vec![],
        AgentMode::Ephemeral,
    );
    agent_type.constructor.name = Some("EphemeralConfigAgent".to_string());
    let package_dir = target_dir.join(bridge_client_directory_name(
        &agent_type.type_name,
        BridgeMode::External,
    ));
    let mut generator = RustBridgeGenerator::new(agent_type, &package_dir, true).unwrap();
    generator.generate().unwrap();

    let lib_rs = std::fs::read_to_string(package_dir.join("src/lib.rs")).unwrap();
    assert!(lib_rs.contains("pub struct EphemeralConfigAgent"));
    assert!(lib_rs.contains("pub fn upsert("));
    for absent in [
        "pub async fn create(",
        "pub async fn get_by_id(",
        "pub async fn agent_id(",
        "target: Option<",
        "Uuid::new_v4",
    ] {
        assert!(!lib_rs.contains(absent), "unexpected {absent}:\n{lib_rs}");
    }
    let compact_lib_rs: String = lib_rs
        .chars()
        .filter(|char| !char.is_whitespace())
        .collect();
    assert!(
        compact_lib_rs.contains("Ok(Self{constructor_parameters:Some(constructor_parameters),})")
    );
}

#[test]
fn bridge_rust_external_rest_and_session_config_use_application_json() {
    let dir = TempDir::new().unwrap();
    let target_dir = Utf8Path::from_path(dir.path()).unwrap();
    let mut agent_type = agent(
        "ConfigAgent",
        "rust",
        vec![],
        vec![method(
            "upload",
            vec![field("input", SchemaType::stream(Some(SchemaType::u8())))],
            None,
        )],
        vec![],
        AgentMode::Durable,
    );
    agent_type.config = vec![local_config(
        vec!["limits", "maximum"],
        SchemaType::S64 {
            restrictions: Some(NumericRestrictions {
                min: Some(NumericBound::Signed(-9_007_199_254_740_993)),
                max: Some(NumericBound::Signed(9_007_199_254_740_993)),
                unit: None,
            }),
            metadata: MetadataEnvelope::default(),
        },
    )];
    let package_dir = target_dir.join(bridge_client_directory_name(
        &agent_type.type_name,
        BridgeMode::External,
    ));
    RustBridgeGenerator::new(agent_type, &package_dir, true)
        .unwrap()
        .generate()
        .unwrap();

    let source = std::fs::read_to_string(package_dir.join("src/lib.rs")).unwrap();
    assert!(source.contains("let __config_json = golem_common::schema::render::to_json_value("));
    assert!(source.contains("value: __config_json.into()"));
    assert!(!source.contains("serde_json::to_value(&__config_value)"));
    let compact: String = source.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(
        compact.contains(
            "pubasyncfncreate(options:crate::__golem_bridge_runtime::CreateOptions<Option<i64>>,)"
        ),
        "{source}"
    );
    // A session names the keyed agent, which carries its own configuration.
    assert!(compact.contains("config:Vec::new()"), "{source}");
}

#[test]
fn bridge_rust_ephemeral_metadata_wrapper_does_not_collide_with_schema_type() {
    let dir = TempDir::new().unwrap();
    let target_dir = Utf8Path::from_path(dir.path()).unwrap();
    let agent_type = agent(
        "AlphaAgent",
        "typescript",
        vec![],
        vec![method(
            "run",
            vec![],
            Some(ref_to("AlphaAgentInvocationResult")),
        )],
        vec![def(
            "AlphaAgentInvocationResult",
            SchemaType::record(vec![]),
        )],
        AgentMode::Ephemeral,
    );

    generate_and_compile(agent_type, target_dir);
}

#[test]
fn guest_generation_uses_logical_ephemeral_proxies_and_invocation_metadata() {
    let dir = TempDir::new().unwrap();
    let target_path = Utf8Path::from_path(dir.path()).unwrap();
    let mut agent_type = agent(
        "AlphaAgent",
        "rust",
        vec![],
        vec![method(
            "run",
            vec![field("value", SchemaType::s32())],
            Some(SchemaType::string()),
        )],
        vec![],
        AgentMode::Ephemeral,
    );
    agent_type.config = vec![local_config(vec!["api-key"], SchemaType::string())];
    let mut generator = RustBridgeGenerator::new_with_mode(
        agent_type,
        target_path,
        true,
        RustBridgeMode::GuestWasmRpc,
    )
    .unwrap();

    generator.generate().unwrap();

    let lib_rs = std::fs::read_to_string(target_path.join("src/lib.rs")).unwrap();
    for ephemeral_shape in [
        "golem_rust::InvocationOutput<",
        "pub async fn upsert(",
        "golem_rust::agentic::__upsert_agent(\n                \"AlphaAgent\",\n                constructor_value,\n            ).await",
        "golem_rust::permissions::__invoke_and_await(",
        ".trigger(\"run\"",
        ".schedule(__golem_bridge_scheduled_time",
    ] {
        assert!(
            without_whitespace(&lib_rs).contains(&without_whitespace(ephemeral_shape)),
            "missing ephemeral guest wasm-rpc API shape {ephemeral_shape}:\n{lib_rs}"
        );
    }
    assert!(!lib_rs.contains("pub struct AlphaAgentInvocationResult"));
    assert!(!lib_rs.contains("_with_metadata"));
    for removed in [
        "EphemeralInvocationResult",
        "async_invoke_and_await",
        "schedule_invocation",
        "schedule_cancelable",
        "CancellationToken",
    ] {
        assert!(
            !lib_rs.contains(removed),
            "removed guest wasm-rpc API shape {removed}:\n{lib_rs}"
        );
    }
    for absent in [
        "pub async fn create(",
        "pub fn get_by_id(",
        "pub async fn agent_id(",
        "Uuid::new_v4",
    ] {
        assert!(!lib_rs.contains(absent), "unexpected {absent}:\n{lib_rs}");
    }

    let shared_target_dir = crate::workspace_path().join("target/shared_bridge_tests");
    let output = std::process::Command::new("cargo")
        .arg("check")
        .arg("--target-dir")
        .arg(shared_target_dir)
        .current_dir(target_path)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "generated ephemeral guest crate failed cargo check\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_generation_compiles_host_managed_capability_methods() {
    let dir = TempDir::new().unwrap();
    let target_path = Utf8Path::from_path(dir.path()).unwrap();
    let template_card = || SchemaType::permission_card(PermissionCardSpec { polymorphic: true });
    let capability_tuple = SchemaType::tuple(vec![
        SchemaType::secret(Default::default()),
        SchemaType::quota_token(Default::default()),
        SchemaType::permission_card(Default::default()),
        template_card(),
    ]);
    let envelope = SchemaType::record(vec![named_field(
        "capabilities",
        SchemaType::list(capability_tuple),
    )]);
    let capability_modalities = multimodal(vec![
        variant_case("secret", Some(SchemaType::secret(Default::default()))),
        variant_case("quota", Some(SchemaType::quota_token(Default::default()))),
        variant_case(
            "permission",
            Some(SchemaType::permission_card(Default::default())),
        ),
    ]);
    let agent_type = agent(
        "CapabilityAgent",
        "rust",
        vec![],
        vec![
            method(
                "transfer",
                vec![field("envelope", ref_to("CapabilityEnvelope"))],
                Some(ref_to("CapabilityEnvelope")),
            ),
            method(
                "transferMultimodal",
                vec![field("capabilities", capability_modalities.clone())],
                Some(capability_modalities),
            ),
            method(
                "delegate",
                vec![
                    field("template", template_card()),
                    field("concrete", SchemaType::permission_card(Default::default())),
                ],
                Some(template_card()),
            ),
            method("with_scope_card", vec![], None),
            method("set_default_scope_card", vec![], None),
            method("clear_default_scope_card", vec![], None),
            method(
                "describe",
                vec![],
                Some(ref_to("CapabilityAgentWithScopeCard")),
            ),
        ],
        vec![
            def("CapabilityEnvelope", envelope),
            def(
                "CapabilityAgentWithScopeCard",
                SchemaType::record(vec![named_field("name", SchemaType::string())]),
            ),
        ],
        AgentMode::Durable,
    );
    let config =
        RustBridgeGeneratorConfig::from_cli(&[".*=Debug,Clone".into()], &[], dir.path()).unwrap();
    let mut generator = RustBridgeGenerator::new_with_mode_and_config(
        agent_type,
        target_path,
        true,
        RustBridgeMode::GuestWasmRpc,
        config,
    )
    .unwrap();
    generator.generate().unwrap();

    let lib_rs = std::fs::read_to_string(target_path.join("src/lib.rs")).unwrap();
    for capability_type in [
        "golem_rust::secrets::GuestSecretHandle",
        "golem_rust::quota::QuotaToken",
        "golem_rust::permissions::PermissionCard",
        "golem_rust::permissions::PolymorphicPermissionCard",
    ] {
        assert!(
            lib_rs.contains(capability_type),
            "missing capability type {capability_type}:\n{lib_rs}"
        );
    }
    // A `polymorphic: true` card is a template card on both sides of a call;
    // a `polymorphic: false` card stays a concrete card.
    let delegate = lib_rs
        .split("pub async fn delegate(")
        .nth(1)
        .and_then(|rest| rest.split('{').next())
        .unwrap_or_else(|| panic!("missing delegate method:\n{lib_rs}"));
    let delegate = delegate.split_whitespace().collect::<Vec<_>>().join(" ");
    let (parameters, result) = delegate
        .split_once(") ->")
        .unwrap_or_else(|| panic!("delegate has no result type: {delegate}"));
    assert!(
        parameters.contains("template: golem_rust::permissions::PolymorphicPermissionCard,")
            && parameters.contains("concrete: golem_rust::permissions::PermissionCard,")
            && result.contains("golem_rust::permissions::PolymorphicPermissionCard"),
        "unexpected delegate signature: {delegate}"
    );
    // User method and type names win over the generated scope-card members,
    // which are renamed.
    for scope_card_item in [
        "pub async fn with_scope_card(",
        "pub async fn set_default_scope_card(",
        "pub async fn clear_default_scope_card(",
        "pub fn with_scope_card1<'a>(",
        "pub fn set_default_scope_card1(",
        "pub fn clear_default_scope_card1(",
        "pub struct CapabilityAgentWithScopeCard<'a>",
        "scope_card: &'a golem_rust::permissions::ScopeCard",
    ] {
        assert!(
            lib_rs.contains(scope_card_item),
            "missing scope-card item {scope_card_item}:\n{lib_rs}"
        );
    }
    assert_eq!(
        lib_rs
            .matches("golem_rust::permissions::__invoke_and_await")
            .count(),
        7,
        "every awaited call, and only awaited calls, must go through the scope-card helper:\n{lib_rs}"
    );
    assert!(!lib_rs.contains("wasm_rpc.invoke_and_await"));
    // Every awaited implementation resolves the scope card before it encodes
    // the input, so a dropped default fails before any argument card moves.
    let impls = lib_rs
        .split("async fn __golem_bridge_invoke_")
        .skip(1)
        .collect::<Vec<_>>();
    assert_eq!(impls.len(), 7, "{lib_rs}");
    for body in impls {
        let body = body.split("pub async fn").next().unwrap();
        let resolve = body
            .find("resolve(__golem_bridge_scope_card)")
            .unwrap_or_else(|| panic!("missing scope-card resolution:\n{body}"));
        let encode = body
            .find("let method_parameters")
            .unwrap_or_else(|| panic!("missing input encoding:\n{body}"));
        assert!(
            resolve < encode,
            "scope card resolved after encoding:\n{body}"
        );
    }
    assert!(!lib_rs.contains("#[derive(Debug, Clone)]\npub struct CapabilityEnvelope"));
    assert!(!lib_rs.contains("#[derive(Debug, Clone)]\npub enum Multimodal0"));

    let shared_target_dir = crate::workspace_path().join("target/shared_bridge_tests");
    let output = std::process::Command::new("cargo")
        .arg("check")
        .arg("--target-dir")
        .arg(shared_target_dir)
        .current_dir(target_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "generated guest capability crate failed cargo check\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn configured_derives_cover_generated_named_and_synthetic_types() {
    let dir = TempDir::new().unwrap();
    let target_path = Utf8Path::from_path(dir.path()).unwrap();
    let media = multimodal(vec![
        variant_case("text", Some(SchemaType::string())),
        variant_case("count", Some(SchemaType::u32())),
    ]);
    let agent_type = agent(
        "DerivedAgent",
        "rust",
        vec![],
        vec![
            method(
                "named",
                vec![field("record", ref_to("OrderRecord"))],
                Some(ref_to("OrderVariant")),
            ),
            method("media", vec![field("media", media.clone())], Some(media)),
            method(
                "language",
                vec![field(
                    "text",
                    unstructured_text_schema_type(TextRestrictions {
                        languages: Some(vec!["en".into(), "de".into()]),
                        ..Default::default()
                    }),
                )],
                None,
            ),
            method(
                "mime",
                vec![field(
                    "binary",
                    unstructured_binary_schema_type(BinaryRestrictions {
                        mime_types: Some(vec!["image/png".into(), "image/jpeg".into()]),
                        ..Default::default()
                    }),
                )],
                None,
            ),
            method("alias", vec![field("alias", ref_to("StringAlias"))], None),
        ],
        vec![
            def(
                "OrderRecord",
                SchemaType::record(vec![named_field("id", SchemaType::u32())]),
            ),
            def(
                "OrderVariant",
                SchemaType::variant(vec![
                    variant_case("empty", None),
                    variant_case("record", Some(ref_to("OrderRecord"))),
                ]),
            ),
            def("StringAlias", SchemaType::string()),
        ],
        AgentMode::Durable,
    );
    let config = RustBridgeGeneratorConfig::from_cli(
        &[
            ".*=PartialEq,Clone".into(),
            "^(OrderRecord|Multimodal0)$=Eq,PartialEq".into(),
        ],
        &[],
        dir.path(),
    )
    .unwrap();
    let mut generator = RustBridgeGenerator::new_with_mode_and_config(
        agent_type,
        target_path,
        true,
        RustBridgeMode::ExternalRest,
        config,
    )
    .unwrap();
    generator.generate().unwrap();

    let source = std::fs::read_to_string(target_path.join("src/lib.rs")).unwrap();
    for type_name in [
        "OrderRecord",
        "OrderVariant",
        "Multimodal0",
        "Languages0",
        "Mimetypes0",
    ] {
        let declaration = ["pub struct ", "pub enum "]
            .into_iter()
            .find_map(|prefix| source.find(&format!("{prefix}{type_name}")))
            .unwrap_or_else(|| panic!("missing generated type {type_name}:\n{source}"));
        let derive = &source[source[..declaration].rfind("#[derive(").unwrap()..declaration];
        assert!(derive.contains("PartialEq"), "{type_name}: {derive}");
        assert_eq!(derive.matches("Clone").count(), 1, "{type_name}: {derive}");
        if matches!(type_name, "OrderRecord" | "Multimodal0") {
            assert_eq!(
                derive.matches("PartialEq").count(),
                1,
                "{type_name}: {derive}"
            );
            assert!(derive.contains("Eq"), "{type_name}: {derive}");
        }
    }
    let alias = source.find("pub type StringAlias").unwrap();
    assert!(
        !source[source[..alias].rfind('\n').unwrap_or(0)..alias].contains("derive"),
        "aliases cannot receive derives:\n{source}"
    );
}

#[test]
fn bridge_rust_external_consumer_can_configure_with_only_generated_dependency() {
    let dir = TempDir::new().unwrap();
    let target_dir = Utf8Path::from_path(dir.path()).unwrap();
    let agent_type = agent(
        "CounterAgent",
        "rust",
        vec![field("name", SchemaType::string())],
        vec![],
        vec![],
        AgentMode::Durable,
    );
    let package_dir = target_dir.join(bridge_client_directory_name(
        &agent_type.type_name,
        BridgeMode::External,
    ));
    let mut generator = RustBridgeGenerator::new(agent_type, &package_dir, true).unwrap();
    generator.generate().unwrap();

    let consumer_dir = target_dir.join("consumer");
    std::fs::create_dir_all(consumer_dir.join("src")).unwrap();
    std::fs::write(
        consumer_dir.join("Cargo.toml"),
        format!(
            r#"[package]
name = "generated-bridge-consumer"
version = "0.0.1"
edition = "2021"

[workspace]

[dependencies]
counter-agent-client = {{ path = {package_dir:?} }}
"#
        ),
    )
    .unwrap();
    std::fs::write(
        consumer_dir.join("src/main.rs"),
        r#"fn main() {
    counter_agent_client::configure(counter_agent_client::GolemServer::Local, "app", "local");
}
"#,
    )
    .unwrap();

    let shared_target_dir = crate::workspace_path().join("target/shared_bridge_tests");
    let output = std::process::Command::new("cargo")
        .arg("check")
        .arg("--target-dir")
        .arg(&shared_target_dir)
        .current_dir(&consumer_dir)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "generated bridge consumer failed to compile with only the generated crate dependency\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn bridge_rust_external_streaming_start_is_unreachable_after_the_reconnect_window() {
    let dir = TempDir::new().unwrap();
    let target_dir = Utf8Path::from_path(dir.path()).unwrap();
    let agent_type = agent(
        "StreamerAgent",
        "rust",
        vec![],
        vec![method(
            "numbers",
            vec![],
            Some(SchemaType::stream(Some(SchemaType::u32()))),
        )],
        vec![],
        AgentMode::Ephemeral,
    );
    let package_dir = target_dir.join(bridge_client_directory_name(
        &agent_type.type_name,
        BridgeMode::External,
    ));
    let mut generator = RustBridgeGenerator::new(agent_type, &package_dir, true).unwrap();
    generator.generate().unwrap();

    let consumer_dir = target_dir.join("consumer");
    std::fs::create_dir_all(consumer_dir.join("src")).unwrap();
    std::fs::write(
        consumer_dir.join("Cargo.toml"),
        format!(
            r#"[package]
name = "generated-bridge-reconnect-consumer"
version = "0.0.1"
edition = "2021"

[workspace]

[dependencies]
streamer-agent-client = {{ path = {package_dir:?} }}
tokio = {{ version = "1", features = ["macros", "rt"] }}
"#
        ),
    )
    .unwrap();
    std::fs::write(
        consumer_dir.join("src/main.rs"),
        r#"use std::time::{Duration, Instant};
use streamer_agent_client::__golem_bridge_runtime::ClientError;
use streamer_agent_client::{GolemServer, ReconnectPolicy, StreamerAgent};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    streamer_agent_client::configure_with_reconnect(
        GolemServer::Custom {
            url: format!("http://{address}").parse().unwrap(),
            token: "token".to_string(),
        },
        "app",
        "local",
        ReconnectPolicy::Within(Duration::from_millis(300)),
    );
    let agent = StreamerAgent::upsert().unwrap();
    let started = Instant::now();
    match agent.numbers().await {
        Err(ClientError::Unreachable { endpoint, window, .. }) => {
            assert!(endpoint.contains(&address.to_string()), "{endpoint}");
            assert_eq!(window, Duration::from_millis(300));
            assert!(started.elapsed() < Duration::from_secs(5));
        }
        Err(error) => panic!("expected an unreachable error, got {error}"),
        Ok(_) => panic!("a closed port answered"),
    }
}
"#,
    )
    .unwrap();

    let shared_target_dir = crate::workspace_path().join("target/shared_bridge_tests");
    let output = std::process::Command::new("cargo")
        .arg("run")
        .arg("--target-dir")
        .arg(&shared_target_dir)
        .current_dir(&consumer_dir)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "generated bridge consumer failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn external_type_only_crate_is_portable_serializable_and_client_free() {
    let dir = TempDir::new().unwrap();
    let target_dir = Utf8Path::from_path(dir.path()).unwrap();
    let restricted_text = unstructured_text_schema_type(TextRestrictions {
        languages: Some(vec!["en".to_string(), "de".to_string()]),
        ..Default::default()
    });
    let restricted_binary = unstructured_binary_schema_type(BinaryRestrictions {
        mime_types: Some(vec!["image/png".to_string(), "application/pdf".to_string()]),
        ..Default::default()
    });
    let envelope = SchemaType::record(vec![
        named_field("recursive", ref_to("recursive-record")),
        named_field("variant", ref_to("portable-variant")),
        named_field("state", ref_to("portable-enum")),
        named_field("restricted-text", restricted_text.clone()),
        named_field(
            "unrestricted-text",
            unstructured_text_schema_type(TextRestrictions::default()),
        ),
        named_field("restricted-binary", restricted_binary.clone()),
        named_field(
            "unrestricted-binary",
            unstructured_binary_schema_type(BinaryRestrictions::default()),
        ),
        named_field(
            "bare-binary",
            SchemaType::binary(BinaryRestrictions::default()),
        ),
        named_field("native-id", SchemaType::uuid()),
    ]);
    let media = multimodal(vec![
        variant_case("caption", Some(restricted_text)),
        variant_case("picture", Some(restricted_binary)),
    ]);
    let agent_type = agent(
        "PortableAgent",
        "rust",
        vec![],
        vec![
            method(
                "round-trip",
                vec![field("value", ref_to("portable-envelope"))],
                Some(ref_to("portable-envelope")),
            ),
            method("media", vec![field("parts", media.clone())], Some(media)),
        ],
        vec![
            def(
                "recursive-record",
                SchemaType::record(vec![
                    named_field("label", SchemaType::string()),
                    named_field("child", SchemaType::option(ref_to("recursive-record"))),
                ]),
            ),
            def(
                "portable-variant",
                SchemaType::variant(vec![
                    variant_case("empty", None),
                    variant_case("record", Some(ref_to("recursive-record"))),
                ]),
            ),
            def(
                "portable-enum",
                SchemaType::r#enum(vec!["ready".to_string(), "waiting".to_string()]),
            ),
            def("portable-envelope", envelope),
        ],
        AgentMode::Durable,
    );
    let package_dir = target_dir.join(bridge_client_directory_name(
        &agent_type.type_name,
        BridgeMode::External,
    ));
    RustBridgeGenerator::new(agent_type, &package_dir, true)
        .unwrap()
        .generate()
        .unwrap();

    cargo_check_with_args(&package_dir, &[]);
    cargo_check_with_args(&package_dir, &["--no-default-features"]);
    cargo_check_with_args(
        &package_dir,
        &["--no-default-features", "--features", "serde"],
    );

    let tree = cargo_output(
        &package_dir,
        &["tree", "--no-default-features", "--edges", "normal"],
    );
    for forbidden in [
        "golem-client",
        "golem-common",
        "reqwest ",
        "reqwest-middleware",
    ] {
        assert!(
            !tree.contains(forbidden),
            "no-default generated crate resolved forbidden dependency {forbidden}:\n{tree}"
        );
    }

    let consumer_dir = target_dir.join("consumer");
    std::fs::create_dir_all(consumer_dir.join("src")).unwrap();
    std::fs::write(
        consumer_dir.join("Cargo.toml"),
        format!(
            r#"[package]
name = "portable-bridge-consumer"
version = "0.0.1"
edition = "2021"

[workspace]

[dependencies]
portable-agent-client = {{ path = {package_dir:?}, default-features = false, features = ["serde"] }}
serde_json = "1"
uuid = "1"
"#
        ),
    )
    .unwrap();
    std::fs::write(
        consumer_dir.join("src/main.rs"),
        r#"use portable_agent_client::*;

fn main() {
    let leaf = RecursiveRecord { label: "leaf".into(), child: None };
    let recursive = RecursiveRecord {
        label: "root".into(),
        child: Some(Box::new(leaf)),
    };
    let value = PortableEnvelope {
        recursive: Box::new(recursive.clone()),
        variant: PortableVariant::record(Box::new(recursive)),
        state: PortableEnum::ready,
        restricted_text: UnstructuredText::from_inline("hello", languages::Languages0::En),
        unrestricted_text: UnstructuredText::from_inline_any("hello"),
        restricted_binary: UnstructuredBinary::from_inline(
            vec![1, 2, 3],
            mimetypes::Mimetypes0::ImagePng,
        ),
        unrestricted_binary: UnstructuredBinary::from_inline(vec![4, 5], "data/test".to_string()),
        bare_binary: AgentBinary { bytes: vec![6, 7], mime_type: None },
        native_id: uuid::Uuid::from_u64_pair(1, 2),
    };
    let media = vec![
        Multimodal0::caption(UnstructuredText::from_inline(
            "caption",
            languages::Languages0::De,
        )),
        Multimodal0::picture(UnstructuredBinary::from_url("https://example.test/image.png")),
    ];
    let value_json = serde_json::to_string(&value).unwrap();
    let media_json = serde_json::to_string(&media).unwrap();
    let _: PortableEnvelope = serde_json::from_str(&value_json).unwrap();
    let _: Vec<Multimodal0> = serde_json::from_str(&media_json).unwrap();
}
"#,
    )
    .unwrap();

    let output = std::process::Command::new("cargo")
        .args(["run", "--quiet"])
        .arg("--target-dir")
        .arg(crate::workspace_path().join("target/shared_bridge_tests"))
        .current_dir(&consumer_dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "portable consumer failed to construct and serde-roundtrip generated values\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let installed_targets = std::process::Command::new("rustup")
        .args(["target", "list", "--installed"])
        .output()
        .unwrap();
    let installed_targets = String::from_utf8(installed_targets.stdout).unwrap();
    assert!(
        installed_targets
            .lines()
            .any(|line| line == "wasm32-unknown-unknown"),
        "wasm32-unknown-unknown must be installed to verify the browser-WASM type-only contract"
    );
    let output = std::process::Command::new("cargo")
        .args(["check", "--target", "wasm32-unknown-unknown"])
        .arg("--target-dir")
        .arg(crate::workspace_path().join("target/shared_bridge_tests"))
        .current_dir(&consumer_dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "portable consumer failed browser-WASM cargo check\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn bridge_rust_agent_named_golem_server_still_compiles() {
    let dir = TempDir::new().unwrap();
    let target_dir = Utf8Path::from_path(dir.path()).unwrap();
    let agent_type = agent(
        "GolemServer",
        "rust",
        vec![],
        vec![],
        vec![],
        AgentMode::Durable,
    );

    generate_and_compile(agent_type, target_dir);
}

#[test]
fn external_agent_named_agent_binary_still_compiles() {
    let dir = TempDir::new().unwrap();
    let target_dir = Utf8Path::from_path(dir.path()).unwrap();
    let agent_type = agent(
        "AgentBinary",
        "rust",
        vec![],
        vec![],
        vec![],
        AgentMode::Durable,
    );
    let package_dir = target_dir.join(bridge_client_directory_name(
        &agent_type.type_name,
        BridgeMode::External,
    ));
    RustBridgeGenerator::new(agent_type, &package_dir, true)
        .unwrap()
        .generate()
        .unwrap();
    std::fs::create_dir(package_dir.join("examples")).unwrap();
    std::fs::write(
        package_dir.join("examples/client.rs"),
        "fn main() { let _ = agent_binary_client::AgentBinary::upsert; }\n",
    )
    .unwrap();

    cargo_check_with_args(&package_dir, &["--example", "client"]);
}

#[test]
fn bridge_rust_agent_named_bridge_still_compiles() {
    let dir = TempDir::new().unwrap();
    let target_dir = Utf8Path::from_path(dir.path()).unwrap();
    let agent_type = agent("bridge", "", vec![], vec![], vec![], AgentMode::Durable);

    generate_and_compile(agent_type, target_dir);
}

#[test]
fn external_portable_helper_and_multimodal_names_are_collision_protected() {
    let dir = TempDir::new().unwrap();
    let target_dir = Utf8Path::from_path(dir.path()).unwrap();
    let media = multimodal(vec![variant_case(
        "binary",
        Some(SchemaType::binary(BinaryRestrictions::default())),
    )]);
    let agent_type = agent(
        "CollisionAgent",
        "typescript",
        vec![],
        vec![
            method(
                "use-helpers",
                vec![
                    field("named", ref_to("AgentBinary")),
                    field("named-multimodal", ref_to("Multimodal0")),
                    field("named-text", ref_to("UnstructuredText")),
                    field("binary", SchemaType::binary(BinaryRestrictions::default())),
                ],
                None,
            ),
            method("media", vec![field("parts", media.clone())], Some(media)),
        ],
        vec![
            def("AgentBinary", SchemaType::record(vec![])),
            def("Multimodal0", SchemaType::record(vec![])),
            def("UnstructuredText", SchemaType::record(vec![])),
        ],
        AgentMode::Durable,
    );
    let package_dir = target_dir.join(bridge_client_directory_name(
        &agent_type.type_name,
        BridgeMode::External,
    ));
    RustBridgeGenerator::new(agent_type, &package_dir, true)
        .unwrap()
        .generate()
        .unwrap();

    cargo_check_with_args(&package_dir, &[]);
    cargo_check_with_args(&package_dir, &["--no-default-features"]);
    let source = std::fs::read_to_string(package_dir.join("src/lib.rs")).unwrap();
    assert!(source.contains("pub struct AgentBinary"));
    assert!(source.contains("pub enum Multimodal1"), "{source}");
}

#[test]
fn test_type_naming_rust_foo_agent() {
    test_type_naming::<RustTypeName>(GuestLanguage::Rust, "FooAgent");
}

#[test]
fn test_type_naming_ts_foo_agent_for_rust_bridge() {
    test_type_naming::<RustTypeName>(GuestLanguage::TypeScript, "FooAgent");
}

fn generate_and_compile(agent_type: AgentTypeSchema, target_dir: &Utf8Path) {
    let package_dir = target_dir.join(bridge_client_directory_name(
        &agent_type.type_name,
        BridgeMode::External,
    ));
    let mut generator = RustBridgeGenerator::new(agent_type, &package_dir, true).unwrap();
    generator.generate().unwrap();

    // Share a single cargo target directory across all bridge compile tests so
    // the generated client crates' dependencies are built once and reused,
    // instead of recompiling them from scratch in each per-test temp dir.
    let shared_target_dir = crate::workspace_path().join("target/shared_bridge_tests");

    assert!(
        std::process::Command::new("cargo")
            .arg("check")
            .arg("--target-dir")
            .arg(&shared_target_dir)
            .current_dir(&package_dir)
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn external_streaming_generation_compiles_recursive_streams_and_config() {
    let dir = TempDir::new().unwrap();
    let target_dir = Utf8Path::from_path(dir.path()).unwrap();
    let streaming_multimodal = multimodal(vec![
        variant_case("bytes", Some(SchemaType::stream(Some(SchemaType::u8())))),
        variant_case("label", Some(SchemaType::string())),
    ]);
    let mut agent_type = agent(
        "StreamingAgent",
        "rust",
        vec![field("name", SchemaType::string())],
        vec![
            method(
                "exchange",
                vec![field("input", ref_to("StreamingInput"))],
                Some(SchemaType::option(ref_to("StreamingOutput"))),
            ),
            method(
                "multimodal",
                vec![field("items", streaming_multimodal.clone())],
                Some(streaming_multimodal),
            ),
            method("status", vec![], Some(SchemaType::string())),
        ],
        vec![
            def(
                "StreamingInput",
                SchemaType::record(vec![named_field(
                    "chunks",
                    SchemaType::list(SchemaType::stream(Some(SchemaType::binary(
                        BinaryRestrictions::default(),
                    )))),
                )]),
            ),
            def(
                "StreamingOutput",
                SchemaType::record(vec![named_field(
                    "parts",
                    SchemaType::list(SchemaType::option(SchemaType::stream(Some(
                        SchemaType::u8(),
                    )))),
                )]),
            ),
        ],
        AgentMode::Durable,
    );
    agent_type.config = vec![local_config(vec!["stream", "mode"], SchemaType::string())];

    let package_dir = target_dir.join(bridge_client_directory_name(
        &agent_type.type_name,
        BridgeMode::External,
    ));
    let config =
        RustBridgeGeneratorConfig::from_cli(&["^Streaming.*=Debug,Clone".into()], &[], dir.path())
            .unwrap();
    let mut generator = RustBridgeGenerator::new_with_mode_and_config(
        agent_type,
        &package_dir,
        true,
        RustBridgeMode::ExternalRest,
        config,
    )
    .unwrap();
    generator.generate().unwrap();
    let source = std::fs::read_to_string(package_dir.join("src/lib.rs")).unwrap();
    for method in ["exchange", "multimodal"] {
        let body = source
            .split(&format!("pub async fn {method}("))
            .nth(1)
            .unwrap()
            .split("let config =")
            .next()
            .unwrap();
        assert!(body.contains("PublicAgentTarget::Id {"), "{body}");
        assert!(body.contains("agent_id: *agent_id"), "{body}");
        assert!(body.contains("expected_fingerprint: Some("), "{body}");
        let compact: String = body.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(compact.contains("AgentFingerprint(*fingerprint"), "{body}");
        assert!(body.contains("PublicAgentTarget::Key {"), "{body}");
    }
    for type_name in ["StreamingInput", "StreamingOutput"] {
        let declaration = source.find(&format!("pub struct {type_name}")).unwrap();
        let derive = &source[source[..declaration].rfind("#[derive(").unwrap()..declaration];
        assert_eq!(derive.matches("Debug").count(), 1, "{type_name}: {derive}");
        assert!(!derive.contains("Clone"), "{type_name}: {derive}");
    }
    cargo_check_with_args(&package_dir, &[]);
    cargo_check_with_args(&package_dir, &["--no-default-features"]);

    let source = std::fs::read_to_string(package_dir.join("src/lib.rs")).unwrap();
    let client_module = source
        .find("mod __golem_bridge_client")
        .expect("generated external bridge must have one client feature boundary");
    for client_only_shape in [
        "pub struct StreamingInput",
        "pub struct StreamingOutput",
        "pub enum Multimodal0",
        "pub struct StreamingAgent",
        "pub async fn exchange(",
        "pub async fn multimodal(",
    ] {
        let position = source.find(client_only_shape).unwrap_or_else(|| {
            panic!("missing streaming client shape {client_only_shape}:\n{source}")
        });
        assert!(
            position > client_module,
            "stream-bearing shape escaped the client feature boundary: {client_only_shape}"
        );
    }
    assert!(
        source[..client_module].contains("pub struct AgentBinary"),
        "portable helpers must remain outside the client boundary"
    );
}

#[test]
fn guest_runtime_prelude_compiles_with_generated_golem_rust_dependency_flags() {
    let dir = tempfile::TempDir::new().unwrap();
    let target_path =
        Utf8PathBuf::from_path_buf(dir.path().join("media-agent-guest-client")).unwrap();
    let mut agent_type = minimal_agent_type("MediaAgent");
    agent_type.mode = AgentMode::Durable;
    agent_type.methods.push(AgentMethodSchema {
        name: "convert".to_string(),
        description: String::new(),
        prompt_hint: None,
        input_schema: InputSchema::parameters(vec![NamedField::user_supplied(
            "input",
            unstructured_binary_schema_type(BinaryRestrictions {
                mime_types: Some(vec!["application/json".to_string()]),
                ..Default::default()
            }),
        )]),
        output_schema: OutputSchema::Single(Box::new(unstructured_text_schema_type(
            TextRestrictions::default(),
        ))),
        http_endpoint: vec![],
        read_only: None,
    });
    agent_type.methods.push(AgentMethodSchema {
        name: "upload".to_string(),
        description: String::new(),
        prompt_hint: None,
        input_schema: InputSchema::parameters(vec![NamedField::user_supplied(
            "input",
            unstructured_binary_schema_type(BinaryRestrictions::default()),
        )]),
        output_schema: OutputSchema::Unit,
        http_endpoint: vec![],
        read_only: None,
    });
    agent_type.methods.push(AgentMethodSchema {
        name: "submit".to_string(),
        description: String::new(),
        prompt_hint: None,
        input_schema: InputSchema::parameters(vec![NamedField::user_supplied(
            "input",
            unstructured_text_schema_type(TextRestrictions::default()),
        )]),
        output_schema: OutputSchema::Unit,
        http_endpoint: vec![],
        read_only: None,
    });
    let mut generator = RustBridgeGenerator::new_with_mode(
        agent_type,
        &target_path,
        true,
        RustBridgeMode::GuestWasmRpc,
    )
    .unwrap();

    generator.generate().unwrap();

    let lib_rs = std::fs::read_to_string(target_path.join("src/lib.rs")).unwrap();
    assert!(
        lib_rs.contains("impl crate::__golem_bridge_runtime::agentic::AllowedMimeTypes"),
        "missing generated MIME restriction impl:\n{lib_rs}"
    );
    assert!(
        lib_rs.contains("UnstructuredBinary<String>"),
        "missing unrestricted binary parameter:\n{lib_rs}"
    );
    assert!(
        lib_rs.contains("::__golem_bridge_runtime::agentic::UnstructuredText as")
            && lib_rs.contains("golem_rust::schema::wit::direct::IntoWire")
            && lib_rs.contains("::write_wire(__source, __writer)"),
        "missing unrestricted text wire encoding:\n{lib_rs}"
    );

    cargo_check(&target_path);
}

#[test]
fn guest_generation_emits_wasm_rpc_cargo_dependencies_and_api_shape() {
    let dir = tempfile::TempDir::new().unwrap();
    let target_path =
        Utf8PathBuf::from_path_buf(dir.path().join("alpha-agent-guest-client")).unwrap();
    let mut agent_type = minimal_agent_type("AlphaAgent");
    agent_type.mode = AgentMode::Durable;
    agent_type.methods.push(AgentMethodSchema {
        name: "run".to_string(),
        description: String::new(),
        prompt_hint: None,
        input_schema: InputSchema::parameters(vec![NamedField::user_supplied(
            "value",
            SchemaType::s32(),
        )]),
        output_schema: OutputSchema::Single(Box::new(SchemaType::string())),
        http_endpoint: vec![],
        read_only: None,
    });
    let mut generator = RustBridgeGenerator::new_with_mode(
        agent_type,
        &target_path,
        true,
        RustBridgeMode::GuestWasmRpc,
    )
    .unwrap();

    generator.generate().unwrap();

    let cargo_toml = std::fs::read_to_string(target_path.join("Cargo.toml")).unwrap();
    assert!(cargo_toml.contains("name = \"alpha-agent-guest-client\""));
    assert!(cargo_toml.contains("golem-rust"));
    assert!(cargo_toml.contains("export_golem_agentic"));
    assert!(cargo_toml.contains("jiff = \"1.0.1\""));
    assert!(
        cargo_toml
            .contains("features = [\"export_golem_agentic\", \"macro\", \"serde_json_types\"]"),
        "{cargo_toml}"
    );
    assert!(cargo_toml.contains("url = \"2.5.7\""));
    assert!(cargo_toml.contains("serde = { version = \"1\""));
    assert!(cargo_toml.contains("uuid = { version = \"1.18.1\""));
    assert!(!cargo_toml.contains("[features]"));
    assert!(!cargo_toml.contains("optional = true"));
    assert!(!cargo_toml.contains("golem-client"));
    assert!(!cargo_toml.contains("reqwest"));

    let lib_rs = std::fs::read_to_string(target_path.join("src/lib.rs")).unwrap();
    for guest_shape in [
        "wasm_rpc: golem_rust::golem_agentic::golem::agent::host::WasmRpc",
        "pub async fn upsert(",
        "pub async fn create(",
        "golem_rust::CreateOptions<()>",
        "pub async fn get_by_id(\n        agent_id: &golem_rust::AgentId,\n    )",
        "pub async fn agent_id(",
        "golem_rust::agentic::__agent_id(&self.wasm_rpc)",
        "golem_rust::agentic::__upsert_agent(\n                \"AlphaAgent\",\n                constructor_value,\n            )",
        "golem_rust::agentic::__create_agent(",
        "golem_rust::agentic::__get_agent_by_id(\"AlphaAgent\", agent_id)",
        "pub async fn run(\n        &self,\n        value: i32,",
        "pub async fn trigger_run(\n        &self,\n        value: i32,\n    ) -> Result<golem_rust::Invocation<",
        "pub async fn schedule_run(\n        &self,\n        value: i32,\n        golem_bridge_scheduled_time: golem_rust::ScheduledTime,\n    ) -> Result<golem_rust::Invocation<",
        "golem_rust::permissions::__invoke_and_await(",
        "WireReader::new",
        ".trigger(\"run\"",
        ".schedule(golem_bridge_scheduled_time",
        "MissingResult",
        "Cancelled { message: String }",
    ] {
        assert!(
            without_whitespace(&lib_rs).contains(&without_whitespace(guest_shape)),
            "missing guest wasm-rpc API shape {guest_shape}:\n{lib_rs}"
        );
    }
    assert!(!lib_rs.contains("fn __golem_bridge_trigger_run"));
    assert!(!lib_rs.contains("fn __golem_bridge_schedule_run"));
    assert!(!lib_rs.contains("schedule_cancelable"));
    assert!(!lib_rs.contains("golem_client"));
    assert!(!lib_rs.contains("reqwest"));
    assert!(!lib_rs.contains("constructor_parameters"));
    assert!(!lib_rs.contains("agent_id: String"));
    assert!(!lib_rs.contains("phantom"));
    assert!(!lib_rs.contains("golem_rust::golem_agentic::golem::agent::host::make_agent_id"));

    let output = std::process::Command::new("cargo")
        .arg("check")
        .arg("--target-dir")
        .arg(crate::workspace_path().join("target/shared_bridge_tests"))
        .current_dir(&target_path)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "generated guest crate cargo check failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_generation_compiles_with_non_copy_constructor_parameters() {
    let dir = tempfile::TempDir::new().unwrap();
    let target_path =
        Utf8PathBuf::from_path_buf(dir.path().join("alpha-agent-guest-client")).unwrap();
    let mut agent_type = minimal_agent_type("AlphaAgent");
    agent_type.mode = AgentMode::Durable;
    agent_type.constructor.input_schema = InputSchema::parameters(vec![NamedField::user_supplied(
        "name",
        SchemaType::string(),
    )]);
    let mut generator = RustBridgeGenerator::new_with_mode(
        agent_type,
        &target_path,
        true,
        RustBridgeMode::GuestWasmRpc,
    )
    .unwrap();

    generator.generate().unwrap();

    let output = std::process::Command::new("cargo")
        .arg("check")
        .arg("--target-dir")
        .arg(crate::workspace_path().join("target/shared_bridge_tests"))
        .current_dir(&target_path)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "generated guest crate with non-Copy constructor parameter failed cargo check\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_generation_compiles_when_constructor_parameter_matches_internal_name() {
    let dir = tempfile::TempDir::new().unwrap();
    let target_path =
        Utf8PathBuf::from_path_buf(dir.path().join("alpha-agent-guest-client")).unwrap();
    let mut agent_type = minimal_agent_type("AlphaAgent");
    agent_type.mode = AgentMode::Durable;
    agent_type.constructor.input_schema = InputSchema::parameters(vec![NamedField::user_supplied(
        "options",
        SchemaType::s32(),
    )]);
    let mut generator = RustBridgeGenerator::new_with_mode(
        agent_type,
        &target_path,
        true,
        RustBridgeMode::GuestWasmRpc,
    )
    .unwrap();

    generator.generate().unwrap();

    let output = std::process::Command::new("cargo")
        .arg("check")
        .arg("--target-dir")
        .arg(crate::workspace_path().join("target/shared_bridge_tests"))
        .current_dir(&target_path)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "generated guest crate with constructor parameter matching an internal name failed cargo check\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_generation_compiles_when_agent_type_name_matches_guest_client_error() {
    let dir = tempfile::TempDir::new().unwrap();
    let target_path =
        Utf8PathBuf::from_path_buf(dir.path().join("client-error-guest-client")).unwrap();
    let mut agent_type = minimal_agent_type("ClientError");
    agent_type.mode = AgentMode::Durable;
    let mut generator = RustBridgeGenerator::new_with_mode(
        agent_type,
        &target_path,
        true,
        RustBridgeMode::GuestWasmRpc,
    )
    .unwrap();

    generator.generate().unwrap();

    let output = std::process::Command::new("cargo")
        .arg("check")
        .arg("--target-dir")
        .arg(crate::workspace_path().join("target/shared_bridge_tests"))
        .current_dir(&target_path)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "generated guest crate with agent type named ClientError failed cargo check\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_generation_compiles_when_agent_type_name_matches_guest_runtime_module() {
    let dir = tempfile::TempDir::new().unwrap();
    let target_path =
        Utf8PathBuf::from_path_buf(dir.path().join("runtime-module-guest-client")).unwrap();
    let mut agent_type = minimal_agent_type("__golem_bridge_runtime");
    agent_type.source_language = "rust".to_string();
    agent_type.mode = AgentMode::Durable;
    let mut generator = RustBridgeGenerator::new_with_mode(
        agent_type,
        &target_path,
        true,
        RustBridgeMode::GuestWasmRpc,
    )
    .unwrap();

    generator.generate().unwrap();

    let output = std::process::Command::new("cargo")
        .arg("check")
        .arg("--target-dir")
        .arg(crate::workspace_path().join("target/shared_bridge_tests"))
        .current_dir(&target_path)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "generated guest crate with agent type named __golem_bridge_runtime failed cargo check\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_generation_compiles_when_method_parameter_is_named_when() {
    let dir = tempfile::TempDir::new().unwrap();
    let target_path =
        Utf8PathBuf::from_path_buf(dir.path().join("alpha-agent-guest-client")).unwrap();
    let mut agent_type = minimal_agent_type("AlphaAgent");
    agent_type.methods.push(AgentMethodSchema {
        name: "run".to_string(),
        description: String::new(),
        prompt_hint: None,
        input_schema: InputSchema::parameters(vec![NamedField::user_supplied(
            "when",
            SchemaType::s32(),
        )]),
        output_schema: OutputSchema::Unit,
        http_endpoint: vec![],
        read_only: None,
    });
    let mut generator = RustBridgeGenerator::new_with_mode(
        agent_type,
        &target_path,
        true,
        RustBridgeMode::GuestWasmRpc,
    )
    .unwrap();

    generator.generate().unwrap();

    let output = std::process::Command::new("cargo")
        .arg("check")
        .arg("--target-dir")
        .arg(crate::workspace_path().join("target/shared_bridge_tests"))
        .current_dir(&target_path)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "generated guest crate with method parameter named when failed cargo check\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_generation_compiles_when_method_name_matches_get_by_id_helper() {
    let dir = tempfile::TempDir::new().unwrap();
    let target_path =
        Utf8PathBuf::from_path_buf(dir.path().join("alpha-agent-guest-client")).unwrap();
    let mut agent_type = minimal_agent_type("AlphaAgent");
    agent_type.mode = AgentMode::Durable;
    agent_type.methods.push(AgentMethodSchema {
        name: "get_by_id".to_string(),
        description: String::new(),
        prompt_hint: None,
        input_schema: InputSchema::parameters(vec![]),
        output_schema: OutputSchema::Unit,
        http_endpoint: vec![],
        read_only: None,
    });
    let mut generator = RustBridgeGenerator::new_with_mode(
        agent_type,
        &target_path,
        true,
        RustBridgeMode::GuestWasmRpc,
    )
    .unwrap();

    generator.generate().unwrap();

    let output = std::process::Command::new("cargo")
        .arg("check")
        .arg("--target-dir")
        .arg(crate::workspace_path().join("target/shared_bridge_tests"))
        .current_dir(&target_path)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "generated guest crate with method named get_by_id failed cargo check\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_generation_compiles_when_method_name_matches_agent_id() {
    let dir = tempfile::TempDir::new().unwrap();
    let target_path =
        Utf8PathBuf::from_path_buf(dir.path().join("alpha-agent-guest-client")).unwrap();
    let mut agent_type = minimal_agent_type("AlphaAgent");
    agent_type.methods.push(AgentMethodSchema {
        name: "agent_id".to_string(),
        description: String::new(),
        prompt_hint: None,
        input_schema: InputSchema::parameters(vec![]),
        output_schema: OutputSchema::Unit,
        http_endpoint: vec![],
        read_only: None,
    });
    let mut generator = RustBridgeGenerator::new_with_mode(
        agent_type,
        &target_path,
        true,
        RustBridgeMode::GuestWasmRpc,
    )
    .unwrap();

    generator.generate().unwrap();

    let output = std::process::Command::new("cargo")
        .arg("check")
        .arg("--target-dir")
        .arg(crate::workspace_path().join("target/shared_bridge_tests"))
        .current_dir(&target_path)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "generated guest crate with method named agent_id failed cargo check\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_generation_compiles_when_method_name_matches_guest_get_helper() {
    let dir = tempfile::TempDir::new().unwrap();
    let target_path =
        Utf8PathBuf::from_path_buf(dir.path().join("alpha-agent-guest-client")).unwrap();
    let mut agent_type = minimal_agent_type("AlphaAgent");
    agent_type.mode = AgentMode::Durable;
    agent_type.methods.push(AgentMethodSchema {
        name: "get".to_string(),
        description: String::new(),
        prompt_hint: None,
        input_schema: InputSchema::parameters(vec![]),
        output_schema: OutputSchema::Unit,
        http_endpoint: vec![],
        read_only: None,
    });
    let mut generator = RustBridgeGenerator::new_with_mode(
        agent_type,
        &target_path,
        true,
        RustBridgeMode::GuestWasmRpc,
    )
    .unwrap();

    generator.generate().unwrap();

    let output = std::process::Command::new("cargo")
        .arg("check")
        .arg("--target-dir")
        .arg(crate::workspace_path().join("target/shared_bridge_tests"))
        .current_dir(&target_path)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "generated guest crate with method named get failed cargo check\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_generation_compiles_when_get_helper_deconflicted_name_matches_user_method() {
    let dir = tempfile::TempDir::new().unwrap();
    let target_path =
        Utf8PathBuf::from_path_buf(dir.path().join("alpha-agent-guest-client")).unwrap();
    let mut agent_type = minimal_agent_type("AlphaAgent");
    agent_type.mode = AgentMode::Durable;
    for method_name in ["get", "get_1"] {
        agent_type.methods.push(AgentMethodSchema {
            name: method_name.to_string(),
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::parameters(vec![]),
            output_schema: OutputSchema::Unit,
            http_endpoint: vec![],
            read_only: None,
        });
    }
    let mut generator = RustBridgeGenerator::new_with_mode(
        agent_type,
        &target_path,
        true,
        RustBridgeMode::GuestWasmRpc,
    )
    .unwrap();

    generator.generate().unwrap();

    let output = std::process::Command::new("cargo")
        .arg("check")
        .arg("--target-dir")
        .arg(crate::workspace_path().join("target/shared_bridge_tests"))
        .current_dir(&target_path)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "generated guest crate with methods named get and get_1 failed cargo check\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_generation_compiles_when_method_name_matches_trigger_wrapper_for_another_method() {
    let dir = tempfile::TempDir::new().unwrap();
    let target_path =
        Utf8PathBuf::from_path_buf(dir.path().join("alpha-agent-guest-client")).unwrap();
    let mut agent_type = minimal_agent_type("AlphaAgent");
    for method_name in ["run", "trigger_run"] {
        agent_type.methods.push(AgentMethodSchema {
            name: method_name.to_string(),
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::parameters(vec![]),
            output_schema: OutputSchema::Unit,
            http_endpoint: vec![],
            read_only: None,
        });
    }
    let mut generator = RustBridgeGenerator::new_with_mode(
        agent_type,
        &target_path,
        true,
        RustBridgeMode::GuestWasmRpc,
    )
    .unwrap();

    generator.generate().unwrap();

    let output = std::process::Command::new("cargo")
        .arg("check")
        .arg("--target-dir")
        .arg(crate::workspace_path().join("target/shared_bridge_tests"))
        .current_dir(&target_path)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "generated guest crate with method named trigger_run next to run failed cargo check\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_generation_compiles_when_reserved_trigger_wrapper_suffix_matches_another_wrapper() {
    let dir = tempfile::TempDir::new().unwrap();
    let target_path =
        Utf8PathBuf::from_path_buf(dir.path().join("alpha-agent-guest-client")).unwrap();
    let mut agent_type = minimal_agent_type("AlphaAgent");
    agent_type.source_language = "rust".to_string();
    for method_name in ["run", "__golem_bridge_trigger_run", "run_1"] {
        agent_type.methods.push(AgentMethodSchema {
            name: method_name.to_string(),
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::parameters(vec![]),
            output_schema: OutputSchema::Unit,
            http_endpoint: vec![],
            read_only: None,
        });
    }
    let mut generator = RustBridgeGenerator::new_with_mode(
        agent_type,
        &target_path,
        true,
        RustBridgeMode::GuestWasmRpc,
    )
    .unwrap();

    generator.generate().unwrap();

    let output = std::process::Command::new("cargo")
        .arg("check")
        .arg("--target-dir")
        .arg(crate::workspace_path().join("target/shared_bridge_tests"))
        .current_dir(&target_path)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "generated guest crate with a reserved trigger wrapper suffix matching another wrapper failed cargo check\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_generation_compiles_when_rust_method_name_matches_reserved_trigger_wrapper() {
    let dir = tempfile::TempDir::new().unwrap();
    let target_path =
        Utf8PathBuf::from_path_buf(dir.path().join("alpha-agent-guest-client")).unwrap();
    let mut agent_type = minimal_agent_type("AlphaAgent");
    agent_type.source_language = "rust".to_string();
    for method_name in ["run", "__golem_bridge_trigger_run"] {
        agent_type.methods.push(AgentMethodSchema {
            name: method_name.to_string(),
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::parameters(vec![]),
            output_schema: OutputSchema::Unit,
            http_endpoint: vec![],
            read_only: None,
        });
    }
    let mut generator = RustBridgeGenerator::new_with_mode(
        agent_type,
        &target_path,
        true,
        RustBridgeMode::GuestWasmRpc,
    )
    .unwrap();

    generator.generate().unwrap();

    let output = std::process::Command::new("cargo")
        .arg("check")
        .arg("--target-dir")
        .arg(crate::workspace_path().join("target/shared_bridge_tests"))
        .current_dir(&target_path)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "generated guest crate with Rust method named __golem_bridge_trigger_run next to run failed cargo check\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_generation_compiles_when_constructor_parameter_matches_config_parameter_name() {
    let dir = tempfile::TempDir::new().unwrap();
    let target_path =
        Utf8PathBuf::from_path_buf(dir.path().join("alpha-agent-guest-client")).unwrap();
    let mut agent_type = minimal_agent_type("AlphaAgent");
    agent_type.mode = AgentMode::Durable;
    agent_type.constructor.input_schema = InputSchema::parameters(vec![NamedField::user_supplied(
        "config_foo",
        SchemaType::s32(),
    )]);
    agent_type.config.push(AgentConfigDeclarationSchema {
        source: AgentConfigSource::Local,
        default_value: None,
        path: vec!["foo".to_string()],
        value_type: SchemaType::string(),
    });
    let mut generator = RustBridgeGenerator::new_with_mode(
        agent_type,
        &target_path,
        true,
        RustBridgeMode::GuestWasmRpc,
    )
    .unwrap();

    generator.generate().unwrap();

    let output = std::process::Command::new("cargo")
        .arg("check")
        .arg("--target-dir")
        .arg(crate::workspace_path().join("target/shared_bridge_tests"))
        .current_dir(&target_path)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "generated guest crate with constructor parameter matching local config parameter failed cargo check\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_generation_emits_self_contained_typed_config_schema_values() {
    let dir = tempfile::TempDir::new().unwrap();
    let target_path =
        Utf8PathBuf::from_path_buf(dir.path().join("alpha-agent-guest-client")).unwrap();
    let mut agent_type = minimal_agent_type("AlphaAgent");
    agent_type.mode = AgentMode::Durable;
    let config_type_id = TypeId::new("config-shared");
    agent_type.schema = SchemaGraph {
        defs: vec![SchemaTypeDef {
            id: config_type_id.clone(),
            name: Some("ConfigShared".to_string()),
            body: SchemaType::record(vec![NamedFieldType {
                name: "label".to_string(),
                body: SchemaType::string(),
                metadata: MetadataEnvelope::default(),
            }]),
        }],
        root: SchemaType::record(vec![]),
    };
    agent_type.config.push(AgentConfigDeclarationSchema {
        source: AgentConfigSource::Local,
        default_value: None,
        path: vec!["shared".to_string()],
        value_type: SchemaType::ref_to(config_type_id),
    });
    let mut generator = RustBridgeGenerator::new_with_mode(
        agent_type,
        &target_path,
        true,
        RustBridgeMode::GuestWasmRpc,
    )
    .unwrap();

    generator.generate().unwrap();

    let lib_rs = std::fs::read_to_string(target_path.join("src/lib.rs")).unwrap();
    assert!(
        lib_rs.contains("config-shared"),
        "generated typed config schema graph must include referenced definitions:\n{lib_rs}"
    );
    assert!(
        lib_rs.contains("__wire::TypedSchemaValue"),
        "generated typed config encoding must build a wire typed value:\n{lib_rs}"
    );
    assert!(
        !lib_rs.contains("golem_rust::encode_typed_schema_value"),
        "generated typed config encoding must not build owned models:\n{lib_rs}"
    );

    let output = std::process::Command::new("cargo")
        .arg("check")
        .arg("--target-dir")
        .arg(crate::workspace_path().join("target/shared_bridge_tests"))
        .current_dir(&target_path)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "generated guest crate with referenced local config type failed cargo check\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_generation_compiles_when_constructor_parameter_is_named_agent_config() {
    let dir = tempfile::TempDir::new().unwrap();
    let target_path =
        Utf8PathBuf::from_path_buf(dir.path().join("alpha-agent-guest-client")).unwrap();
    let mut agent_type = minimal_agent_type("AlphaAgent");
    agent_type.mode = AgentMode::Durable;
    agent_type.constructor.input_schema = InputSchema::parameters(vec![NamedField::user_supplied(
        "agent_config",
        SchemaType::s32(),
    )]);
    agent_type.config.push(AgentConfigDeclarationSchema {
        source: AgentConfigSource::Local,
        default_value: None,
        path: vec!["foo".to_string()],
        value_type: SchemaType::string(),
    });
    let mut generator = RustBridgeGenerator::new_with_mode(
        agent_type,
        &target_path,
        true,
        RustBridgeMode::GuestWasmRpc,
    )
    .unwrap();

    generator.generate().unwrap();

    let output = std::process::Command::new("cargo")
        .arg("check")
        .arg("--target-dir")
        .arg(crate::workspace_path().join("target/shared_bridge_tests"))
        .current_dir(&target_path)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "generated guest crate with constructor parameter named agent_config failed cargo check\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_generation_compiles_when_rust_constructor_parameter_matches_reserved_options_name() {
    let dir = tempfile::TempDir::new().unwrap();
    let target_path =
        Utf8PathBuf::from_path_buf(dir.path().join("alpha-agent-guest-client")).unwrap();
    let mut agent_type = minimal_agent_type("AlphaAgent");
    agent_type.source_language = "rust".to_string();
    agent_type.mode = AgentMode::Durable;
    agent_type.constructor.input_schema = InputSchema::parameters(vec![NamedField::user_supplied(
        "__golem_bridge_options",
        SchemaType::s32(),
    )]);
    let mut generator = RustBridgeGenerator::new_with_mode(
        agent_type,
        &target_path,
        true,
        RustBridgeMode::GuestWasmRpc,
    )
    .unwrap();

    generator.generate().unwrap();

    let output = std::process::Command::new("cargo")
        .arg("check")
        .arg("--target-dir")
        .arg(crate::workspace_path().join("target/shared_bridge_tests"))
        .current_dir(&target_path)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "generated guest crate with Rust constructor parameter matching reserved options name failed cargo check\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_generation_compiles_when_method_parameter_names_sanitize_to_same_ident() {
    let dir = tempfile::TempDir::new().unwrap();
    let target_path =
        Utf8PathBuf::from_path_buf(dir.path().join("alpha-agent-guest-client")).unwrap();
    let mut agent_type = minimal_agent_type("AlphaAgent");
    agent_type.methods.push(AgentMethodSchema {
        name: "run".to_string(),
        description: String::new(),
        prompt_hint: None,
        input_schema: InputSchema::parameters(vec![
            NamedField::user_supplied("foo-bar", SchemaType::s32()),
            NamedField::user_supplied("foo_bar", SchemaType::s32()),
        ]),
        output_schema: OutputSchema::Unit,
        http_endpoint: vec![],
        read_only: None,
    });
    let mut generator = RustBridgeGenerator::new_with_mode(
        agent_type,
        &target_path,
        true,
        RustBridgeMode::GuestWasmRpc,
    )
    .unwrap();

    generator.generate().unwrap();

    let output = std::process::Command::new("cargo")
        .arg("check")
        .arg("--target-dir")
        .arg(crate::workspace_path().join("target/shared_bridge_tests"))
        .current_dir(&target_path)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "generated guest crate with method parameters that sanitize to the same Rust ident failed cargo check\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn generate_tool(tool: golem_common::schema::tool::Tool, dir_name: &str) -> (TempDir, Utf8PathBuf) {
    use golem_cli::bridge_gen::rust::tool::RustToolBridgeGenerator;
    let dir = TempDir::new().unwrap();
    let target_path = Utf8Path::from_path(dir.path()).unwrap().join(dir_name);
    let mut generator = RustToolBridgeGenerator::new(tool, &target_path, true).unwrap();
    generator.generate().unwrap();
    (dir, target_path)
}

fn cargo_check(target_path: &Utf8Path) {
    cargo_check_with_args(target_path, &[]);
}

fn cargo_check_with_args(target_path: &Utf8Path, args: &[&str]) {
    let output = std::process::Command::new("cargo")
        .arg("check")
        .args(args)
        .arg("--target-dir")
        .arg(crate::workspace_path().join("target/shared_bridge_tests"))
        .current_dir(target_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "cargo check failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn cargo_output(target_path: &Utf8Path, args: &[&str]) -> String {
    let output = std::process::Command::new("cargo")
        .args(args)
        .current_dir(target_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "cargo {} failed\nstdout:\n{}\nstderr:\n{}",
        args.join(" "),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn configured_agent_bridges_compile_with_local_custom_derive_dependency() {
    let dir = TempDir::new().unwrap();
    let root = Utf8Path::from_path(dir.path()).unwrap();
    let derive_crate = root.join("custom-derive");
    std::fs::create_dir_all(derive_crate.join("src")).unwrap();
    std::fs::write(
        derive_crate.join("Cargo.toml"),
        "[package]\nname = \"custom-derive\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\nproc-macro = true\n",
    ).unwrap();
    std::fs::write(
        derive_crate.join("src/lib.rs"),
        "extern crate proc_macro;\nuse proc_macro::TokenStream;\n#[proc_macro_derive(Marker)]\npub fn marker(_: TokenStream) -> TokenStream { TokenStream::new() }\n",
    ).unwrap();

    let target = root.join("configured-client");
    let config = RustBridgeGeneratorConfig::from_cli(
        &[".*=custom_derive::Marker".into()],
        &[format!(
            "custom-derive = {{ path = {:?} }}",
            derive_crate.as_str()
        )],
        root.as_std_path(),
    )
    .unwrap();
    let mut generator = RustBridgeGenerator::new_with_mode_and_config(
        code_first_snippets_agent_type(GuestLanguage::Rust, "FooAgent"),
        &target,
        true,
        RustBridgeMode::ExternalRest,
        config,
    )
    .unwrap();
    generator.generate().unwrap();

    let cargo_toml = std::fs::read_to_string(target.join("Cargo.toml")).unwrap();
    let lib_rs = std::fs::read_to_string(target.join("src/lib.rs")).unwrap();
    assert!(cargo_toml.contains("custom-derive"), "{cargo_toml}");
    assert!(lib_rs.contains("custom_derive::Marker"), "{lib_rs}");
    cargo_check(&target);

    let guest_target = root.join("configured-guest-client");
    let guest_config = RustBridgeGeneratorConfig::from_cli(
        &[".*=custom_derive::Marker".into()],
        &[format!(
            "custom-derive = {{ path = {:?} }}",
            derive_crate.as_str()
        )],
        root.as_std_path(),
    )
    .unwrap();
    let mut guest_generator = RustBridgeGenerator::new_with_mode_and_config(
        code_first_snippets_agent_type(GuestLanguage::Rust, "FooAgent"),
        &guest_target,
        true,
        RustBridgeMode::GuestWasmRpc,
        guest_config,
    )
    .unwrap();
    guest_generator.generate().unwrap();
    cargo_check(&guest_target);
}

#[test]
fn guest_agent_and_tool_bridges_use_the_selected_sdk_source() {
    use golem_cli::bridge_gen::rust::tool::RustToolBridgeGenerator;
    use golem_cli::sdk_overrides::{RustDependency, sdk_overrides, workspace_root};

    let dir = TempDir::new().unwrap();
    let root = Utf8Path::from_path(dir.path()).unwrap();
    for testing in [false, true] {
        let agent_target = root.join(format!("agent-{testing}"));
        let tool_target = root.join(format!("tool-{testing}"));
        let mut agent_generator = RustBridgeGenerator::new_with_mode(
            minimal_agent_type("AlphaAgent"),
            &agent_target,
            testing,
            RustBridgeMode::GuestWasmRpc,
        )
        .unwrap();
        agent_generator.generate().unwrap();
        RustToolBridgeGenerator::new(grep_tool(), &tool_target, testing)
            .unwrap()
            .generate()
            .unwrap();

        let expected = if testing {
            RustDependency::Path(workspace_root().unwrap().join("sdks/rust/golem-rust"))
        } else {
            sdk_overrides().unwrap().golem_rust_dependency()
        };
        for target in [agent_target, tool_target] {
            let manifest = std::fs::read_to_string(target.join("Cargo.toml"))
                .unwrap()
                .parse::<toml_edit::DocumentMut>()
                .unwrap();
            let dependency = &manifest["dependencies"]["golem-rust"];
            assert!(dependency.get("git").is_none());
            match &expected {
                RustDependency::Path(path) => {
                    assert_eq!(dependency["path"].as_str(), path.to_str());
                    assert!(dependency.get("version").is_none());
                }
                RustDependency::Version(version) => {
                    assert_eq!(dependency["version"].as_str(), Some(version.as_str()));
                    assert!(dependency.get("path").is_none());
                }
            }
        }
    }
}

#[test]
fn grep_tool_generation_decodes_error_cases_and_compiles() {
    let mut tool = grep_tool();
    let stream = StreamSpec {
        doc: doc("stream"),
        mime: vec![],
        required: true,
    };
    tool.commands.nodes[0].body.as_mut().unwrap().stdin = Some(StreamSpec {
        required: false,
        ..stream.clone()
    });
    let replace = tool.commands.nodes[1].body.as_mut().unwrap();
    replace.stdin = Some(StreamSpec {
        required: false,
        ..stream.clone()
    });
    replace.stderr = Some(stream);
    let (_dir, target_path) = generate_tool(tool, "grep-tool-guest-client");
    let lib_rs = std::fs::read_to_string(target_path.join("src/lib.rs")).unwrap();
    assert!(lib_rs.contains("pub async fn replace("), "{lib_rs}");
    assert!(
        lib_rs.contains("agentic::ToolInvocation<(), std::convert::Infallible>"),
        "{lib_rs}"
    );
    assert!(
        lib_rs.contains("agentic::start_tool_invocation_direct_input("),
        "{lib_rs}"
    );
    assert!(lib_rs.contains(")\n            .await"), "{lib_rs}");
    for shape in [
        "__name: &str",
        "__value: i32",
        "Result<Option<GrepError>, String>",
        "\"bad-pattern\" =>",
        "Some(GrepError::BadPattern(__payload))",
        "\"bad-query\" =>",
        "Some(GrepError::BadQuery(__payload))",
        "\"io\" =>",
        "Some(GrepError::Io)",
        "\"unavailable\" =>",
        "Some(GrepError::Unavailable)",
        "_ => Ok(None)",
    ] {
        assert!(lib_rs.contains(shape), "missing {shape}:\n{lib_rs}");
    }
    for forbidden in [
        "FromSchema",
        "IntoSchema",
        "schema::SchemaValue",
        "golem_rust::TypedSchemaValue",
        "decode_canonical_input_record",
        "try_into_schema_graph",
    ] {
        assert!(
            !lib_rs.contains(forbidden),
            "retained {forbidden}:\n{lib_rs}"
        );
    }
    assert!(!lib_rs.contains("expect_stdout"), "{lib_rs}");
    let checks = r#"
async fn check_root_and_output_tool_handles(
    client: &GrepClient,
    stdin: golem_rust::agentic::InputStream,
    at: golem_rust::ScheduledTime,
    id: &golem_rust::agentic::reflection::OwnedInvocationId,
) {
    use golem_rust::agentic::{ToolError, reflection::Invocation};
    use std::convert::Infallible;
    let _: Result<Invocation<Result<Vec<String>, ToolError<GrepError>>>, ToolError<GrepError>> =
        client.grep_trigger(Default::default(), Default::default(), Default::default(),
            Default::default(), Default::default(), Default::default(), Some(stdin)).await;
    let _: Result<Invocation<Result<Vec<String>, ToolError<GrepError>>>, ToolError<GrepError>> =
        client.grep_schedule(at, Default::default(), Default::default(), Default::default(),
            Default::default(), Default::default(), Default::default()).await;
    let _: Invocation<Result<Vec<String>, ToolError<GrepError>>> = client.grep_invocation(id);
    let _: Result<Invocation<Result<(), ToolError<Infallible>>>, ToolError<Infallible>> =
        client.replace_trigger(Default::default(), Default::default(), Default::default(),
            Default::default(), None).await;
    let _: Result<Invocation<Result<(), ToolError<Infallible>>>, ToolError<Infallible>> =
        client.replace_schedule(at, Default::default(), Default::default(), Default::default(),
            Default::default()).await;
    let _: Invocation<Result<(), ToolError<Infallible>>> = client.replace_invocation(id);
}
"#;
    std::fs::write(
        target_path.join("src/lib.rs"),
        format!("{lib_rs}\n{checks}"),
    )
    .unwrap();
    cargo_check(&target_path);
}
#[test]
fn colliding_names_tool_generation_compiles() {
    let (_dir, target_path) = generate_tool(colliding_names_tool(), "new-tool-guest-client");
    let lib_rs = std::fs::read_to_string(target_path.join("src/lib.rs")).unwrap();
    for shape in [
        "pub fn new() -> Self",
        "pub async fn new1(",
        "pub async fn new2(",
    ] {
        assert!(lib_rs.contains(shape), "missing {shape}:\n{lib_rs}");
    }
    cargo_check(&target_path);
}
#[test]
fn subtree_tool_generation_emits_and_compiles() {
    let (_dir, target_path) = generate_tool(git_tool(), "git-tool-guest-client");
    let lib_rs = std::fs::read_to_string(target_path.join("src/lib.rs")).unwrap();
    for shape in [
        "pub struct GitStashClient",
        "pub fn stash(",
        "pub async fn pop(",
    ] {
        assert!(lib_rs.contains(shape), "missing {shape}:\n{lib_rs}");
    }
    let checks = r#"
async fn check_nested_tool_handles(
    client: &GitStashClient,
    at: golem_rust::ScheduledTime,
    id: &golem_rust::agentic::reflection::OwnedInvocationId,
) {
    use golem_rust::agentic::{ToolError, reflection::Invocation};
    use std::convert::Infallible;
    let _: Result<Invocation<Result<(), ToolError<Infallible>>>, ToolError<Infallible>> =
        client.pop_trigger(Default::default()).await;
    let _: Result<Invocation<Result<(), ToolError<Infallible>>>, ToolError<Infallible>> =
        client.pop_schedule(at, Default::default()).await;
    let _: Invocation<Result<(), ToolError<Infallible>>> = client.pop_invocation(id);
}
"#;
    std::fs::write(
        target_path.join("src/lib.rs"),
        format!("{lib_rs}\n{checks}"),
    )
    .unwrap();
    cargo_check(&target_path);
}

fn minimal_agent_type(type_name: &str) -> AgentTypeSchema {
    AgentTypeSchema {
        kind: golem_common::schema::agent::AgentTypeKind::Regular,
        type_name: AgentTypeName(type_name.to_string()),
        description: String::new(),
        source_language: String::new(),
        schema: SchemaGraph::empty(),
        constructor: AgentConstructorSchema {
            name: None,
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::parameters(vec![]),
        },
        methods: vec![],
        dependencies: vec![],
        mode: AgentMode::Ephemeral,
        serial: true,
        http_mount: None,
        snapshotting: Snapshotting::Disabled(Empty {}),
        config: vec![],
        a2a: None,
    }
}

fn doc(summary: &str) -> Doc {
    Doc {
        summary: summary.to_string(),
        description: String::new(),
        examples: vec![],
    }
}

fn body() -> CommandBody {
    CommandBody {
        prompt_hint: None,
        resource_read: None,
        positionals: Positionals::default(),
        options: vec![],
        flags: vec![],
        constraints: vec![],
        stdin: None,
        stdout: None,
        stderr: None,
        result: None,
        errors: vec![],
        annotations: None,
    }
}

fn tool_node(name: &str) -> CommandNode {
    CommandNode {
        name: name.to_string(),
        aliases: vec![],
        doc: doc(name),
        http: None,
        globals: Globals::default(),
        subcommands: vec![],
        body: None,
    }
}

fn positional(name: &str, type_: SchemaType) -> Positional {
    Positional {
        name: name.to_string(),
        doc: doc(name),
        value_name: None,
        type_,
        default: None,
        required: true,
        accepts_stdio: false,
    }
}

fn option(long: &str, shape: OptionShape) -> OptionSpec {
    OptionSpec {
        long: long.to_string(),
        short: None,
        aliases: vec![],
        doc: doc(long),
        value_name: None,
        shape,
        default: None,
        required: false,
        env_var: None,
    }
}

fn flag(long: &str, shape: FlagShape) -> FlagSpec {
    FlagSpec {
        long: long.to_string(),
        short: None,
        aliases: vec![],
        doc: doc(long),
        shape,
        env_var: None,
    }
}

fn grep_tool() -> Tool {
    let color_type = TypeId::from("color-mode");
    let color_ref = SchemaType::ref_to(color_type.clone());
    let mut root = tool_node("grep");
    root.globals = Globals {
        options: vec![option("color", OptionShape::Scalar(color_ref))],
        flags: vec![flag(
            "case-sensitive",
            FlagShape::BoolFlag(BoolFlagShape {
                default: false,
                negatable: false,
            }),
        )],
    };
    root.subcommands = vec![CommandIndex(1)];
    root.body = Some(CommandBody {
        positionals: Positionals {
            fixed: vec![positional("pattern", SchemaType::string())],
            tail: Some(TailPositional {
                name: "files".to_string(),
                doc: doc("files"),
                value_name: None,
                item_type: SchemaType::string(),
                min: 0,
                max: None,
                separator: None,
                verbatim: false,
                accepts_stdio: false,
            }),
        },
        options: vec![option(
            "max-count",
            OptionShape::OptionalScalar(SchemaType::u32()),
        )],
        flags: vec![flag("verbosity", FlagShape::CountFlag(None))],
        result: Some(ToolResultSpec {
            type_: SchemaType::list(SchemaType::string()),
            doc: doc("matches"),
            formatters: vec![],
            default_formatter: String::new(),
        }),
        errors: vec![
            ErrorCase {
                name: "bad-pattern".to_string(),
                doc: doc("bad pattern"),
                kind: ErrorKind::UsageError,
                exit_code: 2,
                payload: Some(SchemaType::string()),
            },
            ErrorCase {
                name: "io".to_string(),
                doc: doc("io"),
                kind: ErrorKind::RuntimeError,
                exit_code: 1,
                payload: None,
            },
            ErrorCase {
                name: "bad-query".to_string(),
                doc: doc("bad query"),
                kind: ErrorKind::UsageError,
                exit_code: 2,
                payload: Some(SchemaType::string()),
            },
            ErrorCase {
                name: "unavailable".to_string(),
                doc: doc("unavailable"),
                kind: ErrorKind::RuntimeError,
                exit_code: 1,
                payload: None,
            },
        ],
        ..body()
    });
    let mut replace = tool_node("replace");
    replace.body = Some(CommandBody {
        positionals: Positionals {
            fixed: vec![
                positional("pattern", SchemaType::string()),
                positional("replacement", SchemaType::string()),
            ],
            tail: None,
        },
        stdout: Some(StreamSpec {
            doc: doc("stdout"),
            mime: vec![],
            required: true,
        }),
        ..body()
    });
    Tool {
        version: "1".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree {
            nodes: vec![root, replace],
        },
        schema: SchemaGraph {
            defs: vec![SchemaTypeDef {
                id: color_type,
                name: None,
                body: SchemaType::r#enum(vec![
                    "never".to_string(),
                    "always".to_string(),
                    "auto".to_string(),
                ]),
            }],
            root: SchemaType::record(vec![]),
        },
    }
}

fn git_tool() -> Tool {
    let mut root = tool_node("git");
    root.globals.flags = vec![flag("verbose", FlagShape::CountFlag(None))];
    root.subcommands = vec![CommandIndex(1)];
    let mut stash = tool_node("stash");
    stash.globals.options = vec![option("git-dir", OptionShape::Scalar(SchemaType::string()))];
    stash.subcommands = vec![CommandIndex(2)];
    let mut pop = tool_node("pop");
    pop.body = Some(CommandBody {
        options: vec![option(
            "name",
            OptionShape::OptionalScalar(SchemaType::string()),
        )],
        ..body()
    });
    Tool {
        version: "1".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree {
            nodes: vec![root, stash, pop],
        },
        schema: SchemaGraph::empty(),
    }
}

fn colliding_names_tool() -> Tool {
    let mut root = tool_node("new");
    root.body = Some(CommandBody {
        positionals: Positionals {
            fixed: vec![positional("value", SchemaType::string())],
            tail: None,
        },
        errors: vec![
            ErrorCase {
                name: "self".to_string(),
                doc: doc("self"),
                kind: ErrorKind::UsageError,
                exit_code: 2,
                payload: None,
            },
            ErrorCase {
                name: "foo-1".to_string(),
                doc: doc("foo-1"),
                kind: ErrorKind::RuntimeError,
                exit_code: 1,
                payload: Some(SchemaType::string()),
            },
            ErrorCase {
                name: "foo1".to_string(),
                doc: doc("foo1"),
                kind: ErrorKind::RuntimeError,
                exit_code: 1,
                payload: None,
            },
        ],
        ..body()
    });
    root.subcommands = vec![CommandIndex(1)];
    let mut sub = tool_node("new");
    sub.body = Some(CommandBody {
        positionals: Positionals {
            fixed: vec![positional("value", SchemaType::string())],
            tail: None,
        },
        ..body()
    });
    Tool {
        version: "1".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree {
            nodes: vec![root, sub],
        },
        schema: SchemaGraph::empty(),
    }
}

#[test]
fn native_json_clients_compile_in_both_modes() {
    for mode in [RustBridgeMode::ExternalRest, RustBridgeMode::GuestWasmRpc] {
        let dir = TempDir::new().unwrap();
        let package_dir = Utf8Path::from_path(dir.path()).unwrap();
        RustBridgeGenerator::new_with_mode(
            crate::bridge_gen::fixtures::json_agent("rust"),
            package_dir,
            true,
            mode,
        )
        .unwrap()
        .generate()
        .unwrap();
        cargo_check(package_dir);
    }
}

#[test]
fn a2a_handler_clients_compile_in_both_modes() {
    for mode in [RustBridgeMode::ExternalRest, RustBridgeMode::GuestWasmRpc] {
        let dir = TempDir::new().unwrap();
        let package_dir = Utf8Path::from_path(dir.path()).unwrap();
        RustBridgeGenerator::new_with_mode(
            crate::bridge_gen::fixtures::a2a_handler_agent("rust"),
            package_dir,
            true,
            mode,
        )
        .unwrap()
        .generate()
        .unwrap();
        cargo_check(package_dir);
    }
}

fn uuid_agent() -> AgentTypeSchema {
    agent(
        "UuidAgent",
        "scala",
        vec![field("id", SchemaType::uuid())],
        vec![
            method(
                "lookup",
                vec![
                    field("maybe-id", SchemaType::option(SchemaType::uuid())),
                    field("ids", SchemaType::list(SchemaType::uuid())),
                    field("holder", ref_to("id-holder")),
                ],
                Some(SchemaType::uuid()),
            ),
            method("holder", vec![], Some(ref_to("id-holder"))),
            method(
                "shapes",
                vec![
                    field(
                        "by-name",
                        SchemaType::map(SchemaType::string(), SchemaType::uuid()),
                    ),
                    field(
                        "by-id",
                        SchemaType::map(SchemaType::uuid(), SchemaType::u32()),
                    ),
                    field(
                        "pair",
                        SchemaType::tuple(vec![SchemaType::uuid(), SchemaType::u32()]),
                    ),
                    field("choice", ref_to("id-choice")),
                ],
                Some(SchemaType::result(
                    golem_common::schema::schema_type::ResultSpec {
                        ok: Some(Box::new(SchemaType::uuid())),
                        err: Some(Box::new(SchemaType::uuid())),
                    },
                )),
            ),
        ],
        vec![
            def(
                "id-choice",
                SchemaType::variant(vec![
                    variant_case("id", Some(SchemaType::uuid())),
                    variant_case("none", None),
                ]),
            ),
            def(
                "id-holder",
                SchemaType::record(vec![
                    named_field("id", SchemaType::uuid()),
                    named_field("label", SchemaType::string()),
                ]),
            ),
        ],
        AgentMode::Durable,
    )
}

#[test]
fn external_uuid_maps_to_the_uuid_crate_type_and_round_trips() {
    let dir = TempDir::new().unwrap();
    let package_dir = Utf8Path::from_path(dir.path())
        .unwrap()
        .join("uuid-agent-client");
    RustBridgeGenerator::new(uuid_agent(), &package_dir, true)
        .unwrap()
        .generate()
        .unwrap();

    let lib_path = package_dir.join("src/lib.rs");
    let source = std::fs::read_to_string(&lib_path).unwrap();
    assert!(source.contains("pub id: uuid::Uuid"), "{source}");

    let client_module = "mod __golem_bridge_client {\n    use super::*;\n";
    assert!(source.contains(client_module), "{source}");
    let source = source.replacen(
        client_module,
        &format!(
            "{client_module}{}",
            r#"
    #[cfg(test)]
    mod uuid_codec {
        use super::*;
        use crate::__golem_bridge_runtime::schema::SchemaValue;

        #[test]
        fn id_holder_round_trips_through_the_native_uuid() {
            for id in [uuid::Uuid::nil(), uuid::Uuid::max(), uuid::Uuid::from_u64_pair(1, 2)] {
                let encoded = encode_IdHolder(IdHolder { id, label: "a".to_string() }).unwrap();
                let SchemaValue::Record { fields } = &encoded else { panic!("{encoded:?}") };
                assert!(matches!(fields[0], SchemaValue::Uuid(uuid) if uuid == id), "{encoded:?}");
                let decoded = decode_IdHolder(encoded).unwrap();
                assert_eq!(decoded.id, id);
            }
            let halves = SchemaValue::Record { fields: vec![SchemaValue::U64(1), SchemaValue::U64(2)] };
            assert!(decode_IdHolder(SchemaValue::Record { fields: vec![halves, SchemaValue::String("a".to_string())] }).is_err());
        }
    }
"#
        ),
        1,
    );
    std::fs::write(&lib_path, source).unwrap();

    cargo_check_with_args(&package_dir, &[]);
    cargo_check_with_args(&package_dir, &["--no-default-features"]);
    cargo_check_with_args(
        &package_dir,
        &["--no-default-features", "--features", "serde"],
    );
    cargo_test_lib(&package_dir);
}

#[test]
fn guest_uuid_maps_to_the_golem_rust_type_and_round_trips() {
    let dir = TempDir::new().unwrap();
    let package_dir = Utf8Path::from_path(dir.path())
        .unwrap()
        .join("uuid-agent-guest");
    let mut agent_type = uuid_agent();
    agent_type.methods.push(method(
        "ids-stream",
        vec![],
        Some(SchemaType::stream(Some(SchemaType::uuid()))),
    ));
    RustBridgeGenerator::new_with_mode(
        agent_type,
        &package_dir,
        true,
        RustBridgeMode::GuestWasmRpc,
    )
    .unwrap()
    .generate()
    .unwrap();

    let lib_path = package_dir.join("src/lib.rs");
    let mut source = std::fs::read_to_string(&lib_path).unwrap();
    assert!(source.contains("pub id: golem_rust::Uuid"), "{source}");
    assert!(source.contains("fn new_uuid_stream"), "{source}");
    source.push_str(
        r#"
#[cfg(test)]
mod uuid_codec {
    use super::*;

    #[test]
    fn id_holder_round_trips_through_the_native_uuid() {
        for id in [golem_rust::Uuid::nil(), golem_rust::Uuid::max(), golem_rust::Uuid::from_u64_pair(1, 2)] {
            let mut writer = golem_rust::schema::wit::direct::WireWriter::default();
            let root = encode_IdHolder(&IdHolder { id, label: "a".to_string() }, &mut writer).unwrap();
            let tree = writer.finish(root);
            let nodes = &tree.value_nodes;
            let __wire::SchemaValueNode::RecordValue(fields) = &nodes[tree.root as usize] else { panic!("{nodes:?}") };
            assert!(matches!(nodes[fields[0] as usize], __wire::SchemaValueNode::UuidValue(_)), "{nodes:?}");
            let mut reader = golem_rust::schema::wit::direct::WireReader::new(tree.value_nodes);
            let decoded = decode_IdHolder(tree.root, &mut reader).unwrap();
            assert_eq!(decoded.id, id);
        }

        let halves = vec![
            __wire::SchemaValueNode::U64Value(1),
            __wire::SchemaValueNode::U64Value(2),
            __wire::SchemaValueNode::RecordValue(vec![0, 1]),
            __wire::SchemaValueNode::StringValue("a".to_string()),
            __wire::SchemaValueNode::RecordValue(vec![2, 3]),
        ];
        let mut reader = golem_rust::schema::wit::direct::WireReader::new(halves);
        assert!(decode_IdHolder(4, &mut reader).is_err());
    }
}
"#,
    );
    std::fs::write(&lib_path, source).unwrap();

    cargo_check(&package_dir);
    cargo_test_lib(&package_dir);
}

fn rich_scalar_agent() -> AgentTypeSchema {
    use golem_common::schema::schema_type::{QuantitySpec, ResultSpec};
    let weight = SchemaType::quantity(QuantitySpec {
        base_unit: "kg".to_string(),
        allowed_suffixes: vec!["kg".to_string(), "g".to_string()],
        min: None,
        max: None,
    });
    let size = SchemaType::quantity(QuantitySpec {
        base_unit: "B".to_string(),
        allowed_suffixes: vec![],
        min: None,
        max: None,
    });
    agent(
        "RichScalarAgent",
        "typescript",
        vec![field("limit", weight.clone())],
        vec![
            method(
                "weigh",
                vec![field("weight", weight.clone())],
                Some(ref_to("measures")),
            ),
            method(
                "describe",
                vec![
                    field("note", SchemaType::text(TextRestrictions::default())),
                    field("blob", SchemaType::binary(BinaryRestrictions::default())),
                ],
                Some(SchemaType::text(TextRestrictions::default())),
            ),
            method("size", vec![], Some(size.clone())),
        ],
        vec![
            def(
                "choice",
                SchemaType::variant(vec![
                    variant_case("heavy", Some(weight.clone())),
                    variant_case("empty", None),
                ]),
            ),
            def(
                "measures",
                SchemaType::record(vec![
                    named_field("weight", weight),
                    named_field("size", size),
                    named_field("note", SchemaType::text(TextRestrictions::default())),
                    named_field("blob", SchemaType::binary(BinaryRestrictions::default())),
                    named_field(
                        "outcome",
                        SchemaType::result(ResultSpec {
                            ok: None,
                            err: None,
                        }),
                    ),
                    named_field("choice", ref_to("choice")),
                ]),
            ),
        ],
        AgentMode::Durable,
    )
}

#[test]
fn external_rich_scalars_follow_the_schema_and_round_trip() {
    let dir = TempDir::new().unwrap();
    let package_dir = Utf8Path::from_path(dir.path())
        .unwrap()
        .join("rich-scalar-agent-client");
    RustBridgeGenerator::new(rich_scalar_agent(), &package_dir, true)
        .unwrap()
        .generate()
        .unwrap();

    let lib_path = package_dir.join("src/lib.rs");
    let source = std::fs::read_to_string(&lib_path).unwrap();
    assert!(
        source.contains("pub weight: crate::__golem_bridge_types::Quantity<crate::units::UnitKg>"),
        "{source}"
    );
    assert!(
        source.contains("pub note: crate::__golem_bridge_types::AgentText"),
        "{source}"
    );

    let client_module = "mod __golem_bridge_client {\n    use super::*;\n";
    assert!(source.contains(client_module), "{source}");
    let source = source.replacen(
        client_module,
        &format!(
            "{client_module}{}",
            r#"
    #[cfg(test)]
    mod rich_scalar_codec {
        use super::*;
        use crate::__golem_bridge_runtime::schema::{
            BinaryValuePayload, QuantityValue as SchemaQuantity, ResultValuePayload, SchemaValue,
            TextValuePayload, VariantValuePayload,
        };

        fn measures() -> Measures {
            Measures {
                weight: Quantity::new(1500, 3, "kg").unwrap(),
                size: Quantity::new(42, 0, "B").unwrap(),
                note: AgentText { text: "hi".to_string(), language: Some("en".to_string()) },
                blob: AgentBinary { bytes: vec![1, 2], mime_type: Some("image/png".to_string()) },
                outcome: Err(()),
                choice: Choice::Empty,
            }
        }

        fn encoded_fields() -> Vec<SchemaValue> {
            let SchemaValue::Record { fields } = encode_Measures(measures()).unwrap() else { panic!() };
            fields
        }

        #[test]
        fn measures_round_trip() {
            let fields = encoded_fields();
            assert_eq!(fields[0], SchemaValue::Quantity(SchemaQuantity { mantissa: 1500, scale: 3, unit: "kg".to_string() }));
            assert_eq!(fields[2], SchemaValue::Text(TextValuePayload { text: "hi".to_string(), language: Some("en".to_string()) }));
            assert_eq!(fields[3], SchemaValue::Binary(BinaryValuePayload { bytes: vec![1, 2], mime_type: Some("image/png".to_string()) }));
            let decoded = decode_Measures(SchemaValue::Record { fields }).unwrap();
            let expected = measures();
            assert_eq!(decoded.weight, expected.weight);
            assert_eq!(decoded.size, expected.size);
            assert_eq!(decoded.note, expected.note);
            assert_eq!(decoded.blob, expected.blob);
            assert_eq!(decoded.outcome, Err(()));
            assert!(matches!(decoded.choice, Choice::Empty));
        }

        #[test]
        fn quantity_units_follow_the_schema() {
            assert!(Quantity::<crate::units::UnitKg>::new(1, 0, "g").is_ok());
            assert!(Quantity::<crate::units::UnitKg>::new(1, 0, "lb").is_err());
            assert!(Quantity::<crate::units::UnitB>::new(1, 0, "kB").is_err());

            let mut fields = encoded_fields();
            fields[0] = SchemaValue::Quantity(SchemaQuantity { mantissa: 1, scale: 0, unit: "lb".to_string() });
            let error = decode_Measures(SchemaValue::Record { fields }).unwrap_err();
            assert!(error.contains("lb"), "{error}");
        }

        #[test]
        fn unit_cases_and_arms_reject_payloads() {
            let mut fields = encoded_fields();
            fields[4] = SchemaValue::Result(ResultValuePayload::Err { value: Some(Box::new(SchemaValue::Bool(true))) });
            assert!(decode_Measures(SchemaValue::Record { fields }).is_err());

            let mut fields = encoded_fields();
            fields[4] = SchemaValue::Result(ResultValuePayload::Ok { value: Some(Box::new(SchemaValue::Bool(true))) });
            assert!(decode_Measures(SchemaValue::Record { fields }).is_err());

            let mut fields = encoded_fields();
            fields[5] = SchemaValue::Variant(VariantValuePayload { case: 1, payload: Some(Box::new(SchemaValue::Bool(true))) });
            assert!(decode_Measures(SchemaValue::Record { fields }).is_err());
        }
    }
"#
        ),
        1,
    );
    std::fs::write(&lib_path, source).unwrap();

    cargo_check_with_args(&package_dir, &[]);
    cargo_check_with_args(&package_dir, &["--no-default-features"]);
    cargo_check_with_args(
        &package_dir,
        &["--no-default-features", "--features", "serde"],
    );
    cargo_test_lib(&package_dir);
}

#[test]
fn guest_rich_scalars_use_the_sdk_quantity_and_round_trip() {
    let dir = TempDir::new().unwrap();
    let package_dir = Utf8Path::from_path(dir.path())
        .unwrap()
        .join("rich-scalar-agent-guest");
    RustBridgeGenerator::new_with_mode(
        rich_scalar_agent(),
        &package_dir,
        true,
        RustBridgeMode::GuestWasmRpc,
    )
    .unwrap()
    .generate()
    .unwrap();

    let lib_path = package_dir.join("src/lib.rs");
    let mut source = std::fs::read_to_string(&lib_path).unwrap();
    assert!(
        source.contains("pub weight: golem_rust::Quantity<crate::units::UnitKg>"),
        "{source}"
    );
    assert!(
        source.contains("impl golem_rust::QuantityUnit for UnitKg"),
        "{source}"
    );
    source.push_str(
        r#"
#[cfg(test)]
mod rich_scalar_codec {
    use super::*;
    use golem_rust::schema::wit::direct::{WireReader, WireWriter};

    fn measures() -> Measures {
        Measures {
            weight: golem_rust::Quantity::new(1500, 3, "kg").unwrap(),
            size: golem_rust::Quantity::new(42, 0, "B").unwrap(),
            note: AgentText { text: "hi".to_string(), language: Some("en".to_string()) },
            blob: AgentBinary { bytes: vec![1, 2], mime_type: Some("image/png".to_string()) },
            outcome: Err(()),
            choice: Choice::Empty,
        }
    }

    fn encode(value: &Measures) -> __wire::SchemaValueTree {
        let mut writer = WireWriter::default();
        let root = encode_Measures(value, &mut writer).unwrap();
        writer.finish(root)
    }

    fn field_index(tree: &__wire::SchemaValueTree, field: usize) -> usize {
        let __wire::SchemaValueNode::RecordValue(fields) = &tree.value_nodes[tree.root as usize] else { panic!() };
        fields[field] as usize
    }

    #[test]
    fn measures_round_trip() {
        let tree = encode(&measures());
        let nodes = &tree.value_nodes;
        assert!(matches!(&nodes[field_index(&tree, 0)], __wire::SchemaValueNode::QuantityValueNode(q) if q.mantissa == 1500 && q.scale == 3 && q.unit == "kg"), "{nodes:?}");
        assert!(matches!(&nodes[field_index(&tree, 2)], __wire::SchemaValueNode::TextValue(t) if t.text == "hi" && t.language.as_deref() == Some("en")), "{nodes:?}");
        assert!(matches!(&nodes[field_index(&tree, 3)], __wire::SchemaValueNode::BinaryValue(b) if b.bytes == vec![1, 2] && b.mime_type.as_deref() == Some("image/png")), "{nodes:?}");
        let root = tree.root;
        let mut reader = WireReader::new(tree.value_nodes);
        let decoded = decode_Measures(root, &mut reader).unwrap();
        let expected = measures();
        assert_eq!(decoded.weight, expected.weight);
        assert_eq!(decoded.size, expected.size);
        assert_eq!(decoded.note, expected.note);
        assert_eq!(decoded.blob, expected.blob);
        assert_eq!(decoded.outcome, Err(()));
        assert!(matches!(decoded.choice, Choice::Empty));
    }

    #[test]
    fn quantity_units_follow_the_schema() {
        assert!(golem_rust::Quantity::<units::UnitKg>::new(1, 0, "g").is_ok());
        assert!(golem_rust::Quantity::<units::UnitKg>::new(1, 0, "lb").is_err());
        assert!(golem_rust::Quantity::<units::UnitB>::new(1, 0, "kB").is_err());

        let mut tree = encode(&measures());
        let weight = field_index(&tree, 0);
        tree.value_nodes[weight] = __wire::SchemaValueNode::QuantityValueNode(__wire::QuantityValue {
            mantissa: 1,
            scale: 0,
            unit: "lb".to_string(),
        });
        let root = tree.root;
        let mut reader = WireReader::new(tree.value_nodes);
        let error = decode_Measures(root, &mut reader).unwrap_err();
        assert!(error.contains("lb"), "{error}");
    }
}
"#,
    );
    std::fs::write(&lib_path, source).unwrap();

    cargo_check(&package_dir);
    cargo_test_lib(&package_dir);
}

fn time_url_agent() -> AgentTypeSchema {
    use golem_common::schema::schema_type::{PathDirection, PathKind, PathSpec, UrlRestrictions};
    let path = SchemaType::path(PathSpec {
        direction: PathDirection::InOut,
        kind: PathKind::Any,
        allowed_mime_types: None,
        allowed_extensions: None,
    });
    agent(
        "TimeUrlAgent",
        "typescript",
        vec![field("start", SchemaType::datetime())],
        vec![
            method(
                "plan",
                vec![field("schedule", ref_to("schedule"))],
                Some(ref_to("schedule")),
            ),
            method(
                "wait",
                vec![field("until", SchemaType::datetime())],
                Some(SchemaType::duration()),
            ),
        ],
        vec![def(
            "schedule",
            SchemaType::record(vec![
                named_field("at", SchemaType::datetime()),
                named_field("every", SchemaType::duration()),
                named_field("link", SchemaType::url(UrlRestrictions::default())),
                named_field("file", path),
                named_field(
                    "labels",
                    SchemaType::map(SchemaType::string(), SchemaType::u32()),
                ),
                named_field("next", SchemaType::option(SchemaType::datetime())),
            ]),
        )],
        AgentMode::Durable,
    )
}

fn assert_time_url_types(source: &str) {
    for expected in [
        "pub at: jiff::Timestamp",
        "pub every: jiff::SignedDuration",
        "pub link: url::Url",
        "pub file: String",
        "pub labels: Vec<(String, u32)>",
        "pub next: Option<jiff::Timestamp>",
    ] {
        assert!(source.contains(expected), "missing {expected}:\n{source}");
    }
}

const TIME_URL_FIXTURE: &str = r#"
        fn at() -> jiff::Timestamp {
            "2026-01-02T05:04:05.123456789+02:00".parse().unwrap()
        }

        fn schedule() -> Schedule {
            Schedule {
                at: at(),
                every: jiff::SignedDuration::from_nanos(-1_500_000_001),
                link: url::Url::parse("https://example.com/a?b=c").unwrap(),
                file: "/data/report.txt".to_string(),
                labels: vec![("z".to_string(), 1), ("a".to_string(), 2), ("z".to_string(), 3)],
                next: Some(jiff::Timestamp::UNIX_EPOCH),
            }
        }

        fn year(year: i16) -> jiff::Timestamp {
            jiff::civil::date(year, 1, 1).at(0, 0, 0, 0).to_zoned_datetime(jiff::tz::TimeZone::UTC).unwrap().timestamp()
        }
"#;

#[test]
fn external_datetime_duration_url_use_jiff_and_url_types() {
    let dir = TempDir::new().unwrap();
    let package_dir = Utf8Path::from_path(dir.path())
        .unwrap()
        .join("time-url-agent-client");
    RustBridgeGenerator::new(time_url_agent(), &package_dir, true)
        .unwrap()
        .generate()
        .unwrap();

    let lib_path = package_dir.join("src/lib.rs");
    let source = std::fs::read_to_string(&lib_path).unwrap();
    assert_time_url_types(&source);
    assert!(source.contains("until: jiff::Timestamp"), "{source}");

    let client_module = "mod __golem_bridge_client {\n    use super::*;\n";
    assert!(source.contains(client_module), "{source}");
    let source = source.replacen(
        client_module,
        &format!(
            "{client_module}{}{TIME_URL_FIXTURE}{}",
            r#"
    #[cfg(test)]
    mod time_url_codec {
        use super::*;
        use crate::__golem_bridge_runtime::schema::{DurationValuePayload, SchemaValue};
"#,
            r#"
        fn encoded_fields() -> Vec<SchemaValue> {
            let SchemaValue::Record { fields } = encode_Schedule(schedule()).unwrap() else { panic!() };
            fields
        }

        #[test]
        fn schedule_round_trips() {
            let fields = encoded_fields();
            assert_eq!(fields[0], SchemaValue::Datetime { value: at() });
            assert_eq!(fields[1], SchemaValue::Duration(DurationValuePayload { nanoseconds: -1_500_000_001 }));
            assert_eq!(fields[2], SchemaValue::Url { url: "https://example.com/a?b=c".to_string() });
            assert_eq!(fields[3], SchemaValue::Path { path: "/data/report.txt".to_string() });
            let SchemaValue::Map { entries } = &fields[4] else { panic!("{:?}", fields[4]) };
            assert_eq!(entries[0].0, SchemaValue::String("z".to_string()));
            assert_eq!(entries[1].0, SchemaValue::String("a".to_string()));
            let decoded = decode_Schedule(SchemaValue::Record { fields }).unwrap();
            let expected = schedule();
            assert_eq!(decoded.at, expected.at);
            assert_eq!(decoded.every, expected.every);
            assert_eq!(decoded.link, expected.link);
            assert_eq!(decoded.file, expected.file);
            assert_eq!(decoded.labels, expected.labels);
            assert_eq!(decoded.next, expected.next);
        }

        #[test]
        fn duration_covers_the_s64_nanosecond_range() {
            for nanoseconds in [i64::MIN, i64::MAX] {
                let mut value = schedule();
                value.every = jiff::SignedDuration::from_nanos(nanoseconds);
                let fields = encoded_fields_of(value);
                assert_eq!(fields[1], SchemaValue::Duration(DurationValuePayload { nanoseconds }));
                let decoded = decode_Schedule(SchemaValue::Record { fields }).unwrap();
                assert_eq!(decoded.every.as_nanos(), i128::from(nanoseconds));
            }
            let mut value = schedule();
            value.every = jiff::SignedDuration::MAX;
            let error = encode_Schedule(value).unwrap_err();
            assert!(error.contains("nanosecond range"), "{error}");
        }

        fn encoded_fields_of(value: Schedule) -> Vec<SchemaValue> {
            let SchemaValue::Record { fields } = encode_Schedule(value).unwrap() else { panic!() };
            fields
        }

        #[test]
        fn datetime_years_outside_0_to_9999_are_rejected() {
            for edge in [0, 9999] {
                let mut value = schedule();
                value.at = year(edge);
                assert!(encode_Schedule(value).is_ok());
            }
            // Jiff cannot represent year 10000; negative years still need schema validation.
            assert!("+010000-01-01T00:00:00Z".parse::<jiff::Timestamp>().is_err());
            for outside in [-1, -9998] {
                let mut value = schedule();
                value.next = Some(year(outside));
                let error = encode_Schedule(value).unwrap_err();
                assert!(error.contains("outside the supported range"), "{error}");

                let mut fields = encoded_fields();
                fields[0] = SchemaValue::Datetime { value: year(outside) };
                let error = decode_Schedule(SchemaValue::Record { fields }).unwrap_err();
                assert!(error.contains("outside the supported range"), "{error}");
            }
        }

        #[test]
        fn invalid_url_is_rejected_on_decode() {
            let mut fields = encoded_fields();
            fields[2] = SchemaValue::Url { url: "not a url".to_string() };
            let error = decode_Schedule(SchemaValue::Record { fields }).unwrap_err();
            assert!(error.contains("not a url"), "{error}");
        }

        #[cfg(feature = "serde")]
        #[test]
        fn serde_uses_canonical_utc_datetime_text() {
            let json = serde_json::to_value(schedule()).unwrap();
            assert_eq!(json["at"], "2026-01-02T03:04:05.123456789Z");
            assert_eq!(json["next"], "1970-01-01T00:00:00Z");
            assert_eq!(json["link"], "https://example.com/a?b=c");
            let mut offset = json.clone();
            offset["at"] = serde_json::Value::String("2026-01-02T05:04:05.123456789+02:00".to_string());
            let decoded: Schedule = serde_json::from_value(offset).unwrap();
            assert_eq!(decoded.at, at());
            let decoded: Schedule = serde_json::from_value(json).unwrap();
            assert_eq!(decoded.every, schedule().every);
        }
    }
"#
        ),
        1,
    );
    std::fs::write(&lib_path, source).unwrap();

    cargo_check_with_args(&package_dir, &["--no-default-features"]);
    cargo_check_with_args(
        &package_dir,
        &["--no-default-features", "--features", "serde"],
    );
    cargo_test_lib_with_args(&package_dir, &["--features", "serde"]);
}

#[test]
fn guest_datetime_duration_url_use_jiff_and_url_types() {
    let dir = TempDir::new().unwrap();
    let package_dir = Utf8Path::from_path(dir.path())
        .unwrap()
        .join("time-url-agent-guest");
    RustBridgeGenerator::new_with_mode(
        time_url_agent(),
        &package_dir,
        true,
        RustBridgeMode::GuestWasmRpc,
    )
    .unwrap()
    .generate()
    .unwrap();

    let lib_path = package_dir.join("src/lib.rs");
    let mut source = std::fs::read_to_string(&lib_path).unwrap();
    assert_time_url_types(&source);
    source.push_str(&format!(
        "{}{TIME_URL_FIXTURE}{}",
        r#"
#[cfg(test)]
mod time_url_codec {
    use super::*;
    use golem_rust::schema::wit::direct::{WirePreflight, WireReader, WireWriter};
"#,
        r#"
    fn encode(value: &Schedule) -> Result<__wire::SchemaValueTree, String> {
        let mut writer = WireWriter::default();
        let root = encode_Schedule(value, &mut writer)?;
        Ok(writer.finish(root))
    }

    fn field_index(tree: &__wire::SchemaValueTree, field: usize) -> usize {
        let __wire::SchemaValueNode::RecordValue(fields) = &tree.value_nodes[tree.root as usize] else { panic!() };
        fields[field] as usize
    }

    fn decode(tree: __wire::SchemaValueTree) -> Result<Schedule, String> {
        let root = tree.root;
        let mut reader = WireReader::new(tree.value_nodes);
        decode_Schedule(root, &mut reader)
    }

    #[test]
    fn schedule_round_trips() {
        let tree = encode(&schedule()).unwrap();
        let nodes = &tree.value_nodes;
        let expected_at = at();
        assert!(matches!(&nodes[field_index(&tree, 0)], __wire::SchemaValueNode::DatetimeValue(d) if d.seconds == expected_at.as_second() && d.nanoseconds == 123_456_789), "{nodes:?}");
        assert!(matches!(&nodes[field_index(&tree, 1)], __wire::SchemaValueNode::DurationValue(d) if d.nanoseconds == -1_500_000_001), "{nodes:?}");
        assert!(matches!(&nodes[field_index(&tree, 2)], __wire::SchemaValueNode::UrlValue(u) if u == "https://example.com/a?b=c"), "{nodes:?}");
        assert!(matches!(&nodes[field_index(&tree, 3)], __wire::SchemaValueNode::PathValue(p) if p == "/data/report.txt"), "{nodes:?}");
        let decoded = decode(tree).unwrap();
        let expected = schedule();
        assert_eq!(decoded.at, expected.at);
        assert_eq!(decoded.every, expected.every);
        assert_eq!(decoded.link, expected.link);
        assert_eq!(decoded.file, expected.file);
        assert_eq!(decoded.labels, expected.labels);
        assert_eq!(decoded.next, expected.next);
    }

    #[test]
    fn duration_covers_the_s64_nanosecond_range() {
        for nanoseconds in [i64::MIN, i64::MAX] {
            let mut value = schedule();
            value.every = jiff::SignedDuration::from_nanos(nanoseconds);
            let decoded = decode(encode(&value).unwrap()).unwrap();
            assert_eq!(decoded.every.as_nanos(), i128::from(nanoseconds));
        }
        let mut value = schedule();
        value.every = jiff::SignedDuration::MAX;
        let error = encode(&value).unwrap_err();
        assert!(error.contains("nanosecond range"), "{error}");
        let error = preflight_Schedule(&value, &mut WirePreflight::default()).unwrap_err();
        assert!(error.contains("nanosecond range"), "{error}");
    }

    #[test]
    fn datetime_years_outside_0_to_9999_are_rejected() {
        for edge in [0, 9999] {
            let mut value = schedule();
            value.at = year(edge);
            assert!(encode(&value).is_ok());
            assert!(preflight_Schedule(&value, &mut WirePreflight::default()).is_ok());
        }
        assert!("+010000-01-01T00:00:00Z".parse::<jiff::Timestamp>().is_err());
        for outside in [-1, -9998] {
            let mut value = schedule();
            value.next = Some(year(outside));
            let error = encode(&value).unwrap_err();
            assert!(error.contains("outside the supported range"), "{error}");
            let error = preflight_Schedule(&value, &mut WirePreflight::default()).unwrap_err();
            assert!(error.contains("outside the supported range"), "{error}");

            let mut tree = encode(&schedule()).unwrap();
            let index = field_index(&tree, 0);
            let outside = year(outside);
            tree.value_nodes[index] = __wire::SchemaValueNode::DatetimeValue(__wire::Datetime {
                seconds: outside.as_second(),
                nanoseconds: 0,
            });
            let error = decode(tree).unwrap_err();
            assert!(error.contains("outside the supported range"), "{error}");
        }
        let mut tree = encode(&schedule()).unwrap();
        let index = field_index(&tree, 0);
        tree.value_nodes[index] = __wire::SchemaValueNode::DatetimeValue(__wire::Datetime {
            seconds: 253_402_300_800,
            nanoseconds: 0,
        });
        assert!(decode(tree).is_err());
    }

    #[test]
    fn invalid_url_is_rejected_on_decode() {
        let mut tree = encode(&schedule()).unwrap();
        let index = field_index(&tree, 2);
        tree.value_nodes[index] = __wire::SchemaValueNode::UrlValue("not a url".to_string());
        let error = decode(tree).unwrap_err();
        assert!(error.contains("not a url"), "{error}");
    }
}
"#
    ));
    std::fs::write(&lib_path, source).unwrap();

    cargo_check(&package_dir);
    cargo_test_lib(&package_dir);
}

fn cargo_test_lib(target_path: &Utf8Path) {
    cargo_test_lib_with_args(target_path, &[]);
}

fn cargo_test_lib_with_args(target_path: &Utf8Path, args: &[&str]) {
    let output = std::process::Command::new("cargo")
        .args(["test", "--lib"])
        .args(args)
        .arg("--target-dir")
        .arg(crate::workspace_path().join("target/shared_bridge_tests"))
        .current_dir(target_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "generated crate tests failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The source text without whitespace, so that a shape check does not depend on how the
/// formatter wraps the generated code.
fn without_whitespace(text: &str) -> String {
    text.split_whitespace().collect()
}
