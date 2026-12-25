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
    agent, def, field, local_config, method, multi_agent_wrapper_2_types, named_field, ref_to,
    single_agent_wrapper_types, variant_case,
};
use crate::bridge_gen::schema_graph_literals::canonical_carrier_shape;
use crate::bridge_gen::schema_graph_test_fixture::exhaustive_schema_graph;
use crate::bridge_gen::type_naming::test_type_naming;
use camino::Utf8Path;
use golem_cli::bridge_gen::BridgeGenerator;
use golem_cli::bridge_gen::moonbit::moonbit::{
    to_moonbit_constructor_ident, to_moonbit_term_ident, unique_idents, unique_idents_with_reserved,
};
use golem_cli::bridge_gen::moonbit::tool::MoonBitToolBridgeGenerator;
use golem_cli::bridge_gen::moonbit::{
    MoonBitBridgeGenerator, MoonBitBridgeMode, MoonBitTypeName, emit_schema_graph_literal,
};
use golem_cli::bridge_gen::type_naming::TypeName;
use golem_cli::model::language::GuestLanguage;
use golem_cli::sdk_overrides::workspace_root;
use golem_common::model::agent::{AgentConfigSource, AgentMode};
use golem_common::schema::agent::AgentConfigDeclarationSchema;
use golem_common::schema::schema_type::{
    BinaryRestrictions, DiscriminatorRule, NumericBound, NumericRestrictions, PathDirection,
    PathKind, PathSpec, QuantitySpec, TextRestrictions, UnionBranch, UnionSpec, UrlRestrictions,
    VariantCaseType,
};
use golem_common::schema::tool::{
    CommandBody, CommandIndex, CommandNode, CommandTree, Doc, ErrorCase, ErrorKind, Formatter,
    Globals, Positional, Positionals, ResultSpec as ToolResultSpec, StreamSpec, Tool,
};
use golem_common::schema::unstructured::{
    unstructured_binary_schema_type, unstructured_text_schema_type,
};
use golem_common::schema::{
    AgentTypeSchema, MetadataEnvelope, PermissionCardSpec, ResultSpec, Role, SchemaGraph,
    SchemaType, SchemaTypeDef, TypeId,
};
use tempfile::TempDir;
use test_r::{test, test_dep};

#[path = "moonbit_recovery.rs"]
mod recovery;

/// Builds the structural multimodal schema type `list<variant<…> Role::Multimodal>`
/// from `(case_name, payload)` modalities.
fn multimodal(cases: Vec<(&str, SchemaType)>) -> SchemaType {
    let variant = SchemaType::variant(
        cases
            .into_iter()
            .map(|(name, payload)| VariantCaseType {
                name: name.to_string(),
                payload: Some(payload),
                metadata: Default::default(),
            })
            .collect(),
    );
    let mut ty = SchemaType::list(variant);
    ty.metadata_mut().role = Some(Role::Multimodal);
    ty
}

/// A generated MoonBit bridge module, type-checked with `moon check --target
/// native`. The module root is the temp dir itself (the generator writes
/// `moon.mod`, `runtime/`, and `client/` directly under the target path).
struct GeneratedPackage {
    dir: TempDir,
}

impl GeneratedPackage {
    fn new(agent_type: AgentTypeSchema) -> Self {
        let dir = TempDir::new().unwrap();
        let target_dir = Utf8Path::from_path(dir.path()).unwrap();
        let mut generator = MoonBitBridgeGenerator::new(agent_type, target_dir, true).unwrap();
        generator.generate().unwrap();
        let pkg = GeneratedPackage { dir };
        pkg.check();
        pkg
    }

    fn module_dir(&self) -> &Utf8Path {
        Utf8Path::from_path(self.dir.path()).unwrap()
    }

    fn client_source(&self) -> String {
        std::fs::read_to_string(self.module_dir().join("client/client.mbt")).unwrap()
    }

    fn check(&self) {
        let output = std::process::Command::new("moon")
            .arg("check")
            .arg("--target")
            .arg("native")
            .arg("--deny-warn")
            .current_dir(self.module_dir())
            .output()
            .expect("failed to run moon; is it installed?");
        assert!(
            output.status.success(),
            "moon check failed in {}:\nstdout:\n{}\nstderr:\n{}",
            self.module_dir(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    fn test_native(&self) {
        self.test_native_paths(&[]);
    }

    /// Runs the native tests of `paths` in the module, or of the whole module
    /// when `paths` is empty.
    fn test_native_paths(&self, paths: &[&str]) {
        let output = std::process::Command::new("moon")
            .arg("test")
            .arg("--target")
            .arg("native")
            .args(paths)
            .current_dir(self.module_dir())
            .output()
            .expect("failed to run moon; is it installed?");
        assert!(
            output.status.success(),
            "moon test failed in {}:\nstdout:\n{}\nstderr:\n{}",
            self.module_dir(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }
}

fn generate_without_check(agent_type: AgentTypeSchema, mode: MoonBitBridgeMode) -> TempDir {
    let dir = TempDir::new().unwrap();
    let target_dir = Utf8Path::from_path(dir.path()).unwrap();
    let mut generator =
        MoonBitBridgeGenerator::new_with_mode(agent_type, target_dir, true, mode).unwrap();
    generator.generate().unwrap();
    dir
}

fn moon_check_wasm(path: &std::path::Path) {
    let output = std::process::Command::new("moon")
        .arg("-C")
        .arg(path)
        .arg("check")
        .arg("client")
        .args(path.join("consumer").is_dir().then_some("consumer"))
        .arg("--target")
        .arg("wasm")
        .arg("--deny-warn")
        .output()
        .expect("failed to run moon; is it installed?");
    assert!(
        output.status.success(),
        "moon check failed in {}:\nstdout:\n{}\nstderr:\n{}",
        path.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_streams_compile_and_run_occurrence_codecs() {
    let mut fixture = crate::bridge_gen::fixtures::guest_streaming_agent_type("moonbit");
    fixture.schema.defs.push(def(
        "FailureItem",
        SchemaType::record(vec![
            named_field("first", SchemaType::stream(Some(SchemaType::s32()))),
            named_field("narrow", SchemaType::s8()),
            named_field(
                "last",
                SchemaType::list(SchemaType::stream(Some(SchemaType::s32()))),
            ),
        ]),
    ));
    fixture.methods.push(method(
        "failure",
        vec![field(
            "items",
            SchemaType::stream(Some(ref_to("FailureItem"))),
        )],
        None,
    ));
    let guest = generate_without_check(fixture, MoonBitBridgeMode::GuestWasmRpc);
    let source = std::fs::read_to_string(guest.path().join("client/client.mbt")).unwrap();
    for name in [
        "consume",
        "produce",
        "exchange",
        "forward",
        "nested",
        "recursive",
        "shapes",
    ] {
        assert!(!source.contains(&format!("::trigger_{name}(")));
        assert!(!source.contains(&format!("::schedule_{name}(")));
        assert!(!source.contains(&format!("::get_{name}_invocation(")));
    }
    assert!(source.contains("::trigger_status("));
    assert!(source.contains("@agents.encode_invocation_input_async"));
    assert!(source.contains("@schema.AgentStream[@schema.AgentStream[StreamItem]]"));
    assert!(!source.contains("StreamEncodeContext"));
    assert!(!source.contains("register_input_stream"));
    moon_check_wasm(guest.path());
    let manifest = guest.path().join("client/moon.pkg");
    let mut imports = std::fs::read_to_string(&manifest).unwrap();
    imports.push_str(
        "\nimport {\n  \"golemcloud/golem_sdk/async-core\" @async_core,\n} for \"wbtest\"\n",
    );
    std::fs::write(manifest, imports).unwrap();
    std::fs::write(guest.path().join("client/streams_wbtest.mbt"), r#"
///|
fn run_stream_test(body : async () -> Unit) -> Unit raise {
  let mut callback = @async_core.with_waitableset(async fn() {
    body()
    @async_core.task_returned()
  })
  let mut steps = 0
  while callback != 0 {
    steps += 1
    assert_true(steps < 1000)
    assert_eq(callback & 0xf, 1)
    callback = @async_core.cb(0, 0, 0)
  }
}

///|
test "erased schemas keep their occurrence codecs" {
  assert_true(stream_encode_shapes_input_0(12) is @model.S8(12))
  assert_true(stream_encode_shapes_input_1(12) is @model.S32(12))
  assert_true(stream_encode_shapes_input_2(["a"]) is @model.List(_))
  assert_true(stream_encode_shapes_input_3(["a", "b"]) is @model.FixedList(_))
  assert_true(stream_encode_shapes_input_5("a") is @model.Tuple([@model.String("a")]))
  try stream_encode_shapes_input_0(128) catch {
    CodecError(_) => ()
    error => fail(repr(error))
  } noraise { _ => fail("expected narrow integer failure") }
  try stream_encode_shapes_input_3(["a"]) catch {
    CodecError(_) => ()
    error => fail(repr(error))
  } noraise { _ => fail("expected fixed-list failure") }
  run_stream_test(async fn() {
    let narrow = produce_shapes_input_0_stream(async fn(writer) {
      assert_true(writer.write_one(12) is @schema.Accepted)
    })
    assert_eq(narrow.read(), Some(Ok(12)))
    assert_true(narrow.read() is None)
    let single = produce_shapes_input_5_stream(async fn(writer) {
      assert_true(writer.write_one("tuple") is @schema.Accepted)
    })
    assert_eq(single.read(), Some(Ok("tuple")))
    assert_true(single.read() is None)
  })
}

///|
test "native custom streams are lazy recursive and directly forwardable" {
  let calls = Ref(0)
  let released = Ref(0)
  let stream = produce_produce_output_stream(async fn(writer) {
    calls.val += 1
    assert_true(writer.write_one({ label: "root", children: [{ label: "child", children: [] }] }) is @schema.Accepted)
  }, on_unstarted_drop=() => { released.val += 1 })
  let bundle : StreamBundle = { optional: Some(stream), siblings: [], named: {}, outcome: Err("empty") }
  let forwarded = decode_StreamBundle(encode_StreamBundle(bundle))
  assert_eq(calls.val, 0)
  release_StreamBundle(forwarded)
  assert_eq(released.val, 1)
  run_stream_test(async fn() {
    let inner = produce_nested_input_0_0_stream(async fn(writer) {
      assert_true(writer.write_one({ label: "root", children: [{ label: "child", children: [] }] }) is @schema.Accepted)
    })
    let inner = stream_decode_nested_input_0(stream_encode_nested_input_0(inner))
    let item = match inner.read().unwrap() {
      Ok(item) => item
      Err(error) => raise error
    }
    assert_eq(item.label, "root")
    assert_eq(item.children[0].label, "child")
    assert_true(inner.read() is None)
  })
}

///|
test "generated batch release traverses failing fields and unconverted items" {
  let drops = Ref(0)
  fn endpoint() -> @schema.AgentStream[Int] {
    @schema.AgentStream::produce(async fn(_) { fail("must not pull") },
      on_unstarted_drop=() => { drops.val += 1 })
  }
  run_stream_test(async fn() {
    let (writer, stream) = new_failure_input_0_stream()
    let items : Array[FailureItem] = [
      { first: endpoint(), narrow: 128, last: [endpoint(), endpoint()] },
      { first: endpoint(), narrow: 2, last: [endpoint()] },
    ]
    try writer.write_all(items) catch {
      CodecError(message) => assert_eq(message, "s8 value out of range: 128")
      error => fail(repr(error))
    } noraise { _ => fail("expected encoding failure") }
    assert_eq(drops.val, 5)
    writer.close()
    stream.drop()
  })
  let value : @model.SchemaValue = @model.Record([endpoint().to_schema_value(), @model.String("bad"), @model.List([endpoint().to_schema_value()])])
  try decode_FailureItem(value) catch {
    CodecError(_) => ()
    error => fail(repr(error))
  } noraise { _ => fail("expected decoding failure") }
  assert_eq(drops.val, 7)
}
"#).unwrap();
    let output = std::process::Command::new(
        workspace_root()
            .unwrap()
            .join("sdks/moonbit/golem_sdk/scripts/run-sdk-tests.sh"),
    )
    .arg("client")
    .current_dir(guest.path())
    .output()
    .unwrap();
    assert!(
        output.status.success(),
        "generated runtime tests failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_streams_reject_missing_item_schema() {
    let fixture = agent(
        "Untyped",
        "moonbit",
        vec![],
        vec![method("read", vec![], Some(SchemaType::stream(None)))],
        vec![],
        AgentMode::Durable,
    );
    let dir = TempDir::new().unwrap();
    let mut generator = MoonBitBridgeGenerator::new_with_mode(
        fixture,
        Utf8Path::from_path(dir.path()).unwrap(),
        true,
        MoonBitBridgeMode::GuestWasmRpc,
    )
    .unwrap();
    assert!(
        generator
            .generate()
            .unwrap_err()
            .to_string()
            .contains("require an element schema")
    );
}

fn tool_doc(summary: &str) -> Doc {
    Doc {
        summary: summary.to_string(),
        description: String::new(),
        examples: vec![],
    }
}

fn empty_tool_body() -> CommandBody {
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

fn tool_positional(name: &str, type_: SchemaType) -> Positional {
    Positional {
        name: name.to_string(),
        doc: tool_doc(name),
        value_name: None,
        type_,
        default: None,
        required: true,
        accepts_stdio: false,
    }
}

fn tool_node(name: &str) -> CommandNode {
    CommandNode {
        name: name.to_string(),
        aliases: vec![],
        doc: tool_doc(name),
        http: None,
        globals: Globals::default(),
        subcommands: vec![],
        body: None,
    }
}

fn schema_complete_tool() -> Tool {
    let recursive_id = TypeId::new("schema-complete.Recursive");
    let outer_alias_id = TypeId::new("schema-complete.OuterAlias");
    let inner_alias_id = TypeId::new("schema-complete.InnerAlias");
    let tuple_8 = SchemaType::tuple(vec![SchemaType::string(); 8]);
    let tuple_9 = SchemaType::tuple(vec![SchemaType::string(); 9]);

    let mut root = tool_node("new");
    root.subcommands = vec![
        CommandIndex(1),
        CommandIndex(2),
        CommandIndex(3),
        CommandIndex(4),
    ];
    root.body = Some(CommandBody {
        positionals: Positionals {
            fixed: vec![
                tool_positional(
                    "text",
                    unstructured_text_schema_type(TextRestrictions {
                        languages: Some(vec!["en".into(), "de".into()]),
                        ..Default::default()
                    }),
                ),
                tool_positional("items", SchemaType::list(SchemaType::string())),
                tool_positional(
                    "fixed-items",
                    SchemaType::fixed_list(SchemaType::string(), 2),
                ),
                tool_positional("empty-tuple", SchemaType::tuple(vec![])),
                tool_positional(
                    "single-tuple",
                    SchemaType::tuple(vec![SchemaType::string()]),
                ),
                tool_positional("tuple-eight", tuple_8),
                tool_positional("tuple-nine", tuple_9),
                tool_positional(
                    "path",
                    SchemaType::path(PathSpec {
                        direction: PathDirection::InOut,
                        kind: PathKind::Any,
                        allowed_mime_types: None,
                        allowed_extensions: None,
                    }),
                ),
                tool_positional("url", SchemaType::url(UrlRestrictions::default())),
                tool_positional("datetime", SchemaType::datetime()),
                tool_positional("duration", SchemaType::duration()),
                tool_positional("recursive", SchemaType::ref_to(recursive_id.clone())),
                tool_positional("aliased", SchemaType::ref_to(outer_alias_id.clone())),
            ],
            tail: None,
        },
        stdin: Some(StreamSpec {
            doc: tool_doc("stdin"),
            mime: vec!["text/plain".into()],
            required: false,
        }),
        stdout: Some(StreamSpec {
            doc: tool_doc("stdout"),
            mime: vec!["text/plain".into()],
            required: false,
        }),
        result: Some(ToolResultSpec {
            type_: SchemaType::string(),
            doc: tool_doc("result"),
            formatters: vec![Formatter {
                name: "text".into(),
                doc: tool_doc("text"),
            }],
            default_formatter: "text".into(),
        }),
        errors: vec![
            ErrorCase {
                name: "error".into(),
                doc: tool_doc("text error"),
                kind: ErrorKind::RuntimeError,
                exit_code: 1,
                payload: Some(SchemaType::string()),
            },
            ErrorCase {
                name: "error".into(),
                doc: tool_doc("restricted text error"),
                kind: ErrorKind::UsageError,
                exit_code: 2,
                payload: Some(unstructured_text_schema_type(TextRestrictions {
                    languages: Some(vec!["fr".into()]),
                    ..Default::default()
                })),
            },
        ],
        ..empty_tool_body()
    });

    let mut required_streams = tool_node("drop");
    required_streams.body = Some(CommandBody {
        stdin: Some(StreamSpec {
            doc: tool_doc("stdin"),
            mime: vec![],
            required: true,
        }),
        stdout: Some(StreamSpec {
            doc: tool_doc("stdout"),
            mime: vec![],
            required: true,
        }),
        ..empty_tool_body()
    });

    let mut result_only = tool_node("client");
    result_only.body = Some(CommandBody {
        result: Some(ToolResultSpec {
            type_: SchemaType::u64(),
            doc: tool_doc("result"),
            formatters: vec![],
            default_formatter: String::new(),
        }),
        ..empty_tool_body()
    });

    let mut optional_stdout = tool_node("new");
    optional_stdout.body = Some(CommandBody {
        stdout: Some(StreamSpec {
            doc: tool_doc("stdout"),
            mime: vec![],
            required: false,
        }),
        ..empty_tool_body()
    });

    let mut multimodal_output = tool_node("render");
    multimodal_output.body = Some(CommandBody {
        result: Some(ToolResultSpec {
            type_: multimodal(vec![("text", SchemaType::string())]),
            doc: tool_doc("rendered modalities"),
            formatters: vec![],
            default_formatter: String::new(),
        }),
        errors: vec![ErrorCase {
            name: "render-failed".into(),
            doc: tool_doc("render failed"),
            kind: ErrorKind::RuntimeError,
            exit_code: 1,
            payload: Some(multimodal(vec![("text", SchemaType::string())])),
        }],
        ..empty_tool_body()
    });

    Tool {
        version: "1".into(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree {
            nodes: vec![
                root,
                required_streams,
                result_only,
                optional_stdout,
                multimodal_output,
            ],
        },
        schema: SchemaGraph {
            defs: vec![
                SchemaTypeDef {
                    id: recursive_id.clone(),
                    name: Some("Recursive".into()),
                    body: SchemaType::record(vec![named_field(
                        "next",
                        SchemaType::option(SchemaType::ref_to(recursive_id)),
                    )]),
                },
                SchemaTypeDef {
                    id: outer_alias_id,
                    name: Some("OuterAlias".into()),
                    body: SchemaType::ref_to(inner_alias_id.clone()),
                },
                SchemaTypeDef {
                    id: inner_alias_id,
                    name: Some("InnerAlias".into()),
                    body: SchemaType::string(),
                },
            ],
            root: SchemaType::record(vec![]),
        },
    }
}

fn counter_agent() -> AgentTypeSchema {
    agent(
        "CounterAgent",
        "moonbit",
        vec![field("name", SchemaType::string())],
        vec![method("increment", vec![], Some(SchemaType::f64()))],
        vec![],
        AgentMode::Durable,
    )
}

#[test]
fn guest_mode_generates_wasm_rpc_project_layout() {
    let guest = generate_without_check(counter_agent(), MoonBitBridgeMode::GuestWasmRpc);
    let module = std::fs::read_to_string(guest.path().join("moon.mod")).unwrap();
    let workspace = std::fs::read_to_string(guest.path().join("moon.work")).unwrap();
    let sdk_path = workspace_root().unwrap().join("sdks/moonbit/golem_sdk");

    assert!(module.contains("name = \"counter-agent-guest-client\""));
    assert!(module.contains("preferred_target = \"wasm\""));
    assert!(workspace.contains(&serde_json::to_string(&sdk_path).unwrap()));
    assert!(!module.contains("moonbitlang/async"));
    assert!(!guest.path().join("moon.mod.json").exists());
    assert!(!guest.path().join("runtime").exists());

    let moon_pkg = std::fs::read_to_string(guest.path().join("client/moon.pkg")).unwrap();
    assert!(moon_pkg.contains(r#""golemcloud/golem_sdk/agents""#));
    assert!(moon_pkg.contains(r#""golemcloud/golem_sdk/rpc""#));
    assert!(moon_pkg.contains(r#""golemcloud/golem_sdk/schema_model" @model"#));
    assert!(moon_pkg.contains(r#""golemcloud/golem_sdk/schema_model_host" @model_host"#));
    assert!(moon_pkg.contains(r#""golemcloud/golem_sdk/interface/golem/agent/common" @common"#));
    assert!(moon_pkg.contains(r#""golemcloud/golem_sdk/interface/golem/core/types" @types"#));
    assert!(
        moon_pkg
            .contains(r#""golemcloud/golem_sdk/interface/wasi/clocks/system-clock" @systemClock"#)
    );
    assert!(!moon_pkg.contains("moonbitlang/async"));
    assert!(!moon_pkg.contains("/runtime"));
    assert!(!moon_pkg.contains("golemcloud/golem_sdk/tool"));
}

#[test]
fn guest_tool_mode_generates_schema_complete_buildable_consumer_module() {
    let dir = TempDir::new().unwrap();
    let target = Utf8Path::from_path(dir.path()).unwrap();
    let mut generator =
        MoonBitToolBridgeGenerator::new(schema_complete_tool(), target, true).unwrap();
    generator.generate().unwrap();

    let module = std::fs::read_to_string(target.join("moon.mod")).unwrap();
    assert!(module.contains("name = \"new-tool-guest-client\""));
    assert!(module.contains("preferred_target = \"wasm\""));
    assert!(!target.join("runtime").exists());

    let pkg = std::fs::read_to_string(target.join("client/moon.pkg")).unwrap();
    let source = std::fs::read_to_string(target.join("client/client.mbt")).unwrap();
    assert!(!pkg.contains("/runtime"));
    assert!(!source.contains("@runtime"));
    for expected in [
        "pub(all) struct NewClient",
        "pub async fn NewClient::new_2(",
        "pub async fn NewClient::drop_2(",
        "pub async fn NewClient::new_3(",
        "pub async fn NewClient::client(",
        "@tool.TypedToolInvocation[String, NewError]",
        "@tool.TypedToolInvocation[Unit, @tool.NoToolError]",
        ".client.start(",
        "@tool.typed_invocation(invocation, true, false, fn(result)",
        "stdin : @asyncCore.Stream[Byte]?",
        "stdin : @asyncCore.Stream[Byte]",
        "pub(all) enum NewError",
        "Error(String)",
        "Error_2(UnstructuredText)",
        "@tool.CanonicalInputModel::{ fields:",
        "body: @model.FixedList",
        "body: @model.List",
        "body: @model.Path",
        "body: @model.Url",
        "body: @model.Datetime",
        "body: @model.Duration",
        "\"schema-complete.Recursive\"",
        "[\"en\", \"de\"]",
    ] {
        assert!(source.contains(expected), "missing {expected}:\n{source}");
    }

    std::fs::create_dir(target.join("consumer")).unwrap();
    std::fs::write(
        target.join("consumer/moon.pkg"),
        "import {\n  \"new-tool-guest-client/client\" @client,\n}\n",
    )
    .unwrap();
    std::fs::write(
        target.join("consumer/consumer.mbt"),
        r#"pub async fn consume() -> Unit {
  let client = @client.NewClient::new()
  ignore(client.client())
  match client.new_3() {
    Ok(invocation) => {
      ignore(invocation.stdout)
      invocation.cancel()
    }
    Err(_) => ()
  }
  match client.new_3() {
    Ok(invocation) => ignore(invocation.get())
    Err(_) => ()
  }
  match client.new_3() {
    Ok(invocation) => ignore(invocation.collect())
    Err(_) => ()
  }
  client.drop()
}
"#,
    )
    .unwrap();

    moon_check_wasm(dir.path());
}

#[test]
fn guest_tool_mode_moon_checks_fixed_codec_type_name_collision() {
    let dir = TempDir::new().unwrap();
    let target = Utf8Path::from_path(dir.path()).unwrap();
    let mut tool = schema_complete_tool();
    tool.commands.nodes[0].name = "codec".into();
    let mut generator = MoonBitToolBridgeGenerator::new(tool, target, true).unwrap();
    generator.generate().unwrap();

    let source = std::fs::read_to_string(target.join("client/client.mbt")).unwrap();
    assert!(source.contains("pub(all) enum CodecError2"), "{source}");
    moon_check_wasm(dir.path());
}

#[test]
fn guest_tool_mode_generates_name_aware_error_decoder() {
    let dir = TempDir::new().unwrap();
    let target = Utf8Path::from_path(dir.path()).unwrap();
    let mut tool = schema_complete_tool();
    let errors = &mut tool.commands.nodes[0].body.as_mut().unwrap().errors;
    errors[0].name = "first-text".into();
    errors[1].name = "restricted-text".into();
    errors.push(ErrorCase {
        name: "second-text".into(),
        doc: tool_doc("another text error"),
        kind: ErrorKind::RuntimeError,
        exit_code: 3,
        payload: Some(SchemaType::string()),
    });
    errors.push(ErrorCase {
        name: "empty".into(),
        doc: tool_doc("empty error"),
        kind: ErrorKind::RuntimeError,
        exit_code: 4,
        payload: None,
    });
    let mut generator = MoonBitToolBridgeGenerator::new(tool, target, true).unwrap();
    generator.generate().unwrap();

    let source = std::fs::read_to_string(target.join("client/client.mbt")).unwrap();
    for expected in [
        "(name : String, value : @types.TypedSchemaValue) -> Result[NewError, String]?",
        "\"first-text\" => {",
        "\"second-text\" => {",
        "\"empty\" => {",
        "return Some(Ok(NewError::Empty))",
        "_ => None",
    ] {
        assert!(source.contains(expected), "missing {expected}:\n{source}");
    }
    assert!(!source.contains("payload did not match any declared error case"));
    moon_check_wasm(dir.path());
}

#[test]
fn guest_tool_mode_marks_substring_collision_parameter_used() {
    let dir = TempDir::new().unwrap();
    let target = Utf8Path::from_path(dir.path()).unwrap();
    let mut tool = schema_complete_tool();
    tool.commands.nodes[0]
        .body
        .as_mut()
        .unwrap()
        .positionals
        .fixed[3]
        .name = "mod".into();
    let mut generator = MoonBitToolBridgeGenerator::new(tool, target, true).unwrap();
    generator.generate().unwrap();

    moon_check_wasm(dir.path());
}

#[test]
fn guest_mode_reserves_unstructured_support_type_names() {
    let user_type = def(
        "UnstructuredText",
        SchemaType::record(vec![named_field("value", SchemaType::string())]),
    );
    let agent = agent(
        "CollisionAgent",
        "moonbit",
        vec![field("value", ref_to("UnstructuredText"))],
        vec![],
        vec![user_type],
        AgentMode::Durable,
    );
    let guest = generate_without_check(agent, MoonBitBridgeMode::GuestWasmRpc);

    let output = std::process::Command::new("moon")
        .arg("-C")
        .arg(guest.path())
        .arg("check")
        .arg("client")
        .arg("--target")
        .arg("wasm")
        .arg("--deny-warn")
        .output()
        .expect("failed to run moon; is it installed?");
    assert!(
        output.status.success(),
        "guest moon check failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_mode_emits_standalone_schema_value_codecs_and_moon_checks() {
    let guest = generate_without_check(kitchen_sink_agent(), MoonBitBridgeMode::GuestWasmRpc);
    let source = std::fs::read_to_string(guest.path().join("client/client.mbt")).unwrap();

    assert!(source.contains("pub(all) suberror CodecError"));
    assert!(source.contains("-> @model.SchemaValue"));
    assert!(source.contains("@model.SchemaValue::FixedList("));
    assert!(source.contains("@model.SchemaValue::Datetime("));
    assert!(!source.contains("@runtime"));
    assert!(!source.contains("IntoSchema"));
    assert!(!source.contains("FromSchema"));
    assert!(source.contains("pub(all) struct KitchenAgentClient"));

    let output = std::process::Command::new("moon")
        .arg("-C")
        .arg(guest.path())
        .arg("check")
        .arg("client")
        .arg("--target")
        .arg("wasm")
        .arg("--deny-warn")
        .output()
        .expect("failed to run moon; is it installed?");
    assert!(
        output.status.success(),
        "guest moon check failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_mode_moon_checks_host_managed_capability_methods() {
    let capability_tuple = SchemaType::tuple(vec![
        SchemaType::secret(Default::default()),
        SchemaType::quota_token(Default::default()),
        SchemaType::permission_card(Default::default()),
    ]);
    let envelope = SchemaType::record(vec![named_field(
        "capabilities",
        SchemaType::list(capability_tuple),
    )]);
    let capability_modalities = multimodal(vec![
        ("secret", SchemaType::secret(Default::default())),
        ("quota", SchemaType::quota_token(Default::default())),
        (
            "permission",
            SchemaType::permission_card(Default::default()),
        ),
    ]);
    let agent_type = agent(
        "CapabilityAgent",
        "moonbit",
        vec![],
        vec![
            method(
                "transfer",
                vec![field("envelope", ref_to("capability-envelope"))],
                Some(ref_to("capability-envelope")),
            ),
            method(
                "transferMultimodal",
                vec![field("capabilities", capability_modalities.clone())],
                Some(capability_modalities),
            ),
        ],
        vec![def("capability-envelope", envelope)],
        AgentMode::Durable,
    );
    let guest = generate_without_check(agent_type, MoonBitBridgeMode::GuestWasmRpc);
    let source = std::fs::read_to_string(guest.path().join("client/client.mbt")).unwrap();
    let package = std::fs::read_to_string(guest.path().join("client/moon.pkg")).unwrap();

    assert!(source.contains("@model.GuestSecretHandle"));
    assert!(source.contains("@quota.QuotaToken"));
    assert!(source.contains("@permissions.PermissionCard"));
    assert!(!source.contains("GuestPermissionCardHandle"));
    assert!(source.contains("@schema.to_value_as"));
    assert!(source.contains("@schema.from_value_as"));
    assert!(package.contains("\"golemcloud/golem_sdk/quota\""));
    assert!(package.contains("\"golemcloud/golem_sdk/permissions\""));
    assert!(package.contains("\"golemcloud/golem_sdk/schema\""));
    moon_check_wasm(guest.path());

    let without_quota = generate_without_check(
        agent(
            "SecretAgent",
            "moonbit",
            vec![],
            vec![method(
                "transfer",
                vec![field("secret", SchemaType::secret(Default::default()))],
                Some(SchemaType::secret(Default::default())),
            )],
            vec![],
            AgentMode::Durable,
        ),
        MoonBitBridgeMode::GuestWasmRpc,
    );
    let package = std::fs::read_to_string(without_quota.path().join("client/moon.pkg")).unwrap();
    assert!(!package.contains("golemcloud/golem_sdk/quota"));
}

#[test]
fn guest_mode_emits_native_agent_client_and_exact_config_graph() {
    let mut agent_type = agent(
        "ConfiguredCounter",
        "moonbit",
        vec![field("name", SchemaType::string())],
        vec![
            method(
                "read",
                vec![field("delta", SchemaType::s32())],
                Some(SchemaType::s64()),
            ),
            method("reset", vec![], None),
        ],
        vec![],
        AgentMode::Durable,
    );
    agent_type.config = vec![AgentConfigDeclarationSchema {
        source: AgentConfigSource::Local,
        default_value: None,
        path: vec!["limits".into(), "retries".into()],
        value_type: SchemaType::S64 {
            restrictions: Some(NumericRestrictions {
                min: Some(NumericBound::Signed(1)),
                max: Some(NumericBound::Signed(9)),
                unit: Some("attempts".into()),
            }),
            metadata: MetadataEnvelope::default(),
        },
    }];
    let guest = generate_without_check(agent_type, MoonBitBridgeMode::GuestWasmRpc);
    let source = std::fs::read_to_string(guest.path().join("client/client.mbt")).unwrap();

    assert!(source.contains("pub(all) struct ConfiguredCounterClient"));
    assert!(source.contains("@rpc.AgentClient::upsert(\"ConfiguredCounter\", constructor_input)"));
    assert!(source.contains(
        "@rpc.AgentClient::create(\"ConfiguredCounter\", constructor_input, keyed~, config=agent_config, env~)"
    ));
    assert!(source.contains("@rpc.AgentClient::get_by_id(\"ConfiguredCounter\", agent_id)"));
    assert!(source.contains(
        "pub async fn ConfiguredCounterClient::get_by_id(agent_id : @schema.AgentId) -> ConfiguredCounterClient raise {"
    ));
    assert!(source.contains("pub async fn[T] ConfiguredCounterClient::scoped("));
    assert!(source.contains("let client = ConfiguredCounterClient::upsert("));
    assert!(source.contains("scheduled_at : @systemClock.Instant"));
    assert!(source.contains(
        "pub async fn ConfiguredCounterClient::agent_id(self : ConfiguredCounterClient) -> @schema.AgentId {"
    ));
    assert!(source.contains("pub fn ConfiguredCounterClient::drop("));
    assert!(source.contains("self.client.invoke_and_await(\"read\", input, scope_card?).value"));
    assert!(source.contains(
        "pub async fn ConfiguredCounterClient::read(self : ConfiguredCounterClient, delta : Int, scope_card? : @permissions.ScopeCard) -> Int64 {"
    ));
    assert!(source.contains(
        "pub fn ConfiguredCounterClient::set_default_scope_card(self : ConfiguredCounterClient, card : @permissions.ScopeCard?) -> Unit {"
    ));
    // The scope card is checked before the input encoding moves any argument.
    let read_body = &source[source
        .find("pub async fn ConfiguredCounterClient::read(")
        .unwrap()..];
    let check = read_body
        .find("self.client.check_scope_card(scope_card?)")
        .unwrap();
    let encode = read_body.find("@agents.encode_invocation_input").unwrap();
    assert!(check < encode);
    assert!(!source.contains("self.client.invoke(\"read\", input, scope_card"));
    assert!(source.contains(
        "pub async fn ConfiguredCounterClient::trigger_read(self : ConfiguredCounterClient, delta : Int) -> @rpc.Invocation[Int64] {"
    ));
    assert!(source.contains(
        "pub async fn ConfiguredCounterClient::schedule_read(self : ConfiguredCounterClient, scheduled_at : @systemClock.Instant, delta : Int) -> @rpc.Invocation[Int64] {"
    ));
    assert!(source.contains(
        "pub fn ConfiguredCounterClient::get_read_invocation(id : @rpc.InvocationId) -> @rpc.Invocation[Int64] {"
    ));
    assert!(source.contains("self.client.trigger(\"read\", input,"));
    assert!(source.contains("self.client.schedule(scheduled_at, \"read\", input,"));
    assert!(source.contains("@rpc.Invocation::get(id,"));
    assert!(!source.contains("self.client.invoke("));
    assert!(!source.contains("schedule_invocation"));
    assert!(!source.contains("schedule_cancelable"));
    assert!(source.contains("@types.Signed(1L)"));
    assert!(source.contains("@types.Signed(9L)"));
    assert!(source.contains("Some(\"attempts\")"));
    assert!(!source.contains("typed_config_value"));

    std::fs::create_dir(guest.path().join("consumer")).unwrap();
    std::fs::write(
        guest.path().join("consumer/moon.pkg"),
        "import {\n  \"configured-counter-guest-client/client\" @client,\n  \"golemcloud/golem_sdk/interface/golem/agent/common\" @common,\n}\n",
    )
    .unwrap();
    std::fs::write(
        guest.path().join("consumer/consumer.mbt"),
        r#"pub async fn call_provider(name : String) -> Int64 {
  @client.ConfiguredCounterClient::scoped(
    name,
    async fn(provider) {
      provider.read(1)
    },
  )
}
"#,
    )
    .unwrap();

    let output = std::process::Command::new("moon")
        .arg("-C")
        .arg(guest.path())
        .arg("check")
        .args(["client", "consumer"])
        .arg("--target")
        .arg("wasm")
        .output()
        .expect("failed to run moon; is it installed?");
    assert!(
        output.status.success(),
        "guest moon check failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_mode_attaches_scope_cards_to_awaited_calls_only() {
    let agent_type = agent(
        "Delegate",
        "moonbit",
        vec![],
        vec![
            method(
                "forward",
                vec![
                    field("scope_card", SchemaType::string()),
                    field("scope_card_2", SchemaType::u32()),
                    field("card", SchemaType::permission_card(Default::default())),
                ],
                Some(SchemaType::permission_card(Default::default())),
            ),
            method("set_default_scope_card", vec![], None),
        ],
        vec![],
        AgentMode::Durable,
    );
    let guest = generate_without_check(agent_type, MoonBitBridgeMode::GuestWasmRpc);
    let source = std::fs::read_to_string(guest.path().join("client/client.mbt")).unwrap();

    // A user parameter named `scope_card` is renamed away from the label and
    // from every other parameter.
    assert!(source.contains(
        "pub async fn DelegateClient::forward(self : DelegateClient, scope_card_2 : String, scope_card_2_2 : UInt, card : @permissions.PermissionCard, scope_card? : @permissions.ScopeCard) -> @permissions.PermissionCard {"
    ));
    // A user method cannot shadow the generated client default setter.
    assert!(source.contains("pub async fn DelegateClient::set_default_scope_card_2("));
    assert!(!source.contains("trigger_forward(self : DelegateClient, scope_card_2 : String, scope_card_2_2 : UInt, card : @permissions.PermissionCard, scope_card?"));

    std::fs::create_dir(guest.path().join("consumer")).unwrap();
    std::fs::write(
        guest.path().join("consumer/moon.pkg"),
        "import {\n  \"delegate-guest-client/client\" @client,\n  \"golemcloud/golem_sdk/permissions\",\n}\n",
    )
    .unwrap();
    std::fs::write(
        guest.path().join("consumer/consumer.mbt"),
        r#"pub async fn delegate(
  scope : @permissions.ScopeCard,
  card : @permissions.PermissionCard,
) -> @permissions.PermissionCard {
  let client = @client.DelegateClient::upsert()
  defer client.drop()
  client.set_default_scope_card(Some(scope))
  client.set_default_scope_card_2(scope_card=scope)
  client.set_default_scope_card(None)
  client.forward("value", 2, card, scope_card=scope)
}
"#,
    )
    .unwrap();
    moon_check_wasm(guest.path());
}

#[test]
fn guest_mode_maps_polymorphic_permission_cards_to_template_cards() {
    let template = || SchemaType::permission_card(PermissionCardSpec { polymorphic: true });
    let concrete = || SchemaType::permission_card(PermissionCardSpec { polymorphic: false });
    let agent_type = agent(
        "TemplateHolder",
        "moonbit",
        vec![],
        vec![
            method(
                "exchange",
                vec![field("template", template()), field("card", concrete())],
                Some(template()),
            ),
            method(
                "templates",
                vec![field("cards", SchemaType::list(template()))],
                Some(SchemaType::option(concrete())),
            ),
        ],
        vec![],
        AgentMode::Durable,
    );
    let guest = generate_without_check(agent_type, MoonBitBridgeMode::GuestWasmRpc);
    let source = std::fs::read_to_string(guest.path().join("client/client.mbt")).unwrap();

    assert!(source.contains(
        "pub async fn TemplateHolderClient::exchange(self : TemplateHolderClient, template : @permissions.PolymorphicPermissionCard, card : @permissions.PermissionCard, scope_card? : @permissions.ScopeCard) -> @permissions.PolymorphicPermissionCard {"
    ));
    assert!(source.contains(
        "pub async fn TemplateHolderClient::templates(self : TemplateHolderClient, cards : Array[@permissions.PolymorphicPermissionCard], scope_card? : @permissions.ScopeCard) -> @permissions.PermissionCard? {"
    ));

    // The typed client accepts each card only where its kind is declared.
    std::fs::create_dir(guest.path().join("consumer")).unwrap();
    let consumer_package = "import {\n  \"template-holder-guest-client/client\" @client,\n  \"golemcloud/golem_sdk/permissions\",\n}\n";
    std::fs::write(guest.path().join("consumer/moon.pkg"), consumer_package).unwrap();
    std::fs::write(
        guest.path().join("consumer/consumer.mbt"),
        r#"pub async fn exchange(
  template : @permissions.PolymorphicPermissionCard,
  card : @permissions.PermissionCard,
) -> @permissions.PermissionCard? {
  let client = @client.TemplateHolderClient::upsert()
  defer client.drop()
  let returned = client.exchange(template, card)
  client.templates([returned])
}
"#,
    )
    .unwrap();
    moon_check_wasm(guest.path());

    std::fs::write(
        guest.path().join("consumer/consumer.mbt"),
        r#"pub async fn swap(
  template : @permissions.PolymorphicPermissionCard,
  card : @permissions.PermissionCard,
) -> Unit {
  ignore(@client.TemplateHolderClient::upsert().exchange(card, template))
}
"#,
    )
    .unwrap();
    let output = std::process::Command::new("moon")
        .arg("-C")
        .arg(guest.path())
        .arg("check")
        .args(["client", "consumer"])
        .arg("--target")
        .arg("wasm")
        .output()
        .expect("failed to run moon; is it installed?");
    let diagnostics = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !output.status.success() && diagnostics.contains("Expr Type Mismatch"),
        "swapped card kinds unexpectedly compiled:\n{diagnostics}"
    );
}

#[test]
fn guest_mode_consumers_cannot_forge_or_serialize_permission_cards() {
    let agent_type = agent(
        "CardHolder",
        "moonbit",
        vec![],
        vec![method(
            "keep",
            vec![field(
                "card",
                SchemaType::permission_card(Default::default()),
            )],
            None,
        )],
        vec![],
        AgentMode::Durable,
    );
    let guest = generate_without_check(agent_type, MoonBitBridgeMode::GuestWasmRpc);
    let forgery_dir = guest.path().join("forgery");
    std::fs::create_dir(&forgery_dir).unwrap();

    let check_forgery = |imports: &str, body: &str| -> String {
        std::fs::write(
            forgery_dir.join("moon.pkg"),
            format!("import {{\n{imports}\n}}\n\nsupported_targets = \"+wasm\"\n"),
        )
        .unwrap();
        std::fs::write(forgery_dir.join("forgery.mbt"), body).unwrap();
        let output = std::process::Command::new("moon")
            .arg("-C")
            .arg(guest.path())
            .arg("check")
            .args(["client", "forgery"])
            .arg("--target")
            .arg("wasm")
            .output()
            .expect("failed to run moon; is it installed?");
        let diagnostics = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !output.status.success(),
            "forgery unexpectedly compiled:\n{body}\n{diagnostics}"
        );
        diagnostics
    };
    let assert_rejected = |imports: &str, body: &str, expected: &str| {
        let diagnostics = check_forgery(imports, body);
        assert!(
            diagnostics.contains(expected),
            "expected `{expected}` in the diagnostics:\n{diagnostics}"
        );
    };

    let permissions = "  \"golemcloud/golem_sdk/permissions\",\n  \"golemcloud/golem_sdk/interface/golem/core/types\" @types,";

    // No struct literal builds a card.
    assert_rejected(
        permissions,
        r#"pub fn forge(raw : @types.PermissionCard) -> @permissions.PermissionCard {
  { handle: raw }
}
"#,
        "@golemcloud/golem_sdk/permissions.PermissionCard, which is a abstract type and not a struct",
    );
    // No constructor turns a raw resource index into a card.
    assert_rejected(
        permissions,
        r#"pub fn forge() -> @permissions.PermissionCard {
  @permissions.PermissionCard::from_raw(@types.PermissionCard::PermissionCard(7))
}
"#,
        "has no method from_raw",
    );
    // No constructor or parser builds a card ID.
    assert_rejected(
        permissions,
        r#"pub fn forge(uuid : @types.Uuid) -> @permissions.CardId {
  { uuid, }
}
"#,
        "@golemcloud/golem_sdk/permissions.CardId, which is a abstract type and not a struct",
    );
    // A card has no JSON codec.
    assert_rejected(
        permissions,
        r#"pub fn serialize(card : @permissions.PermissionCard) -> Json {
  card.to_json()
}
"#,
        "has no method to_json",
    );
    // The take-once holder lives in an SDK-internal package that user code
    // cannot import.
    assert_rejected(
        "  \"golemcloud/golem_sdk/internal/permission_card\" @card,\n  \"golemcloud/golem_sdk/interface/golem/core/types\" @types,",
        r#"pub fn forge() -> @card.GuestPermissionCardHandle {
  @card.adopt(@types.PermissionCard::PermissionCard(7))
}
"#,
        "Cannot import internal package golemcloud/golem_sdk/internal/permission_card",
    );
    // The holder that a card shares with its schema value hands out no raw
    // handle: its package is internal, so no operation on it is callable.
    let with_schema = "  \"golemcloud/golem_sdk/permissions\",\n  \"golemcloud/golem_sdk/schema\",\n  \"golemcloud/golem_sdk/interface/golem/core/types\" @types,";
    assert_rejected(
        with_schema,
        r#"pub fn steal(card : @permissions.PermissionCard) -> @types.PermissionCard? {
  match @schema.to_value_as(card) {
    PermissionCard(holder) => holder.take()
    _ => None
  }
}
"#,
        "package golemcloud/golem_sdk/internal/permission_card is not imported",
    );
    // A template card is built only by the SDK, has no JSON codec, and is not
    // a concrete card or a scope card.
    assert_rejected(
        permissions,
        r#"pub fn forge(card : @permissions.PermissionCard) -> @permissions.PolymorphicPermissionCard {
  { handle: card.handle }
}
"#,
        "@golemcloud/golem_sdk/permissions.PolymorphicPermissionCard, which is a abstract type and not a struct",
    );
    assert_rejected(
        permissions,
        r#"pub fn forge() -> @permissions.PolymorphicPermissionCard {
  @permissions.PolymorphicPermissionCard::from_raw(@types.PermissionCard::PermissionCard(7))
}
"#,
        "has no method from_raw",
    );
    assert_rejected(
        permissions,
        r#"pub fn serialize(card : @permissions.PolymorphicPermissionCard) -> Json {
  card.to_json()
}
"#,
        "has no method to_json",
    );
    assert_rejected(
        permissions,
        r#"pub fn convert(card : @permissions.PolymorphicPermissionCard) -> @permissions.PermissionCard {
  card
}
"#,
        "Expr Type Mismatch",
    );
    assert_rejected(
        permissions,
        r#"pub async fn scope(card : @permissions.PolymorphicPermissionCard) -> @permissions.ScopeCard {
  @permissions.derive_scope([], @permissions.Bounds::new(), scope_parents=[card])
}
"#,
        "Expr Type Mismatch",
    );
    // A wallet entry is built only by the SDK, so user code cannot label a
    // card.
    assert_rejected(
        permissions,
        r#"pub fn label(card : @permissions.PolymorphicPermissionCard) -> @permissions.WalletCard {
  Template(card)
}
"#,
        "Cannot create values of the read-only type: Template",
    );
    // A scope card is a different type: no struct literal builds one, it has
    // no consuming operations and no schema support, and it is not a
    // permission card.
    assert_rejected(
        permissions,
        r#"pub fn forge(card : @permissions.ScopeCard) -> @permissions.ScopeCard {
  { handle: card.handle }
}
"#,
        "Cannot create values of the read-only type: @golemcloud/golem_sdk/permissions.ScopeCard",
    );
    for consuming in [
        "revoke()",
        "install(Agent(target))",
        "derive_child(@permissions.Bounds::new())",
    ] {
        assert_rejected(
            permissions,
            &format!(
                "pub fn consume(card : @permissions.ScopeCard, target : @types.AgentId) -> Unit {{\n  ignore(card.{consuming})\n}}\n"
            ),
            &format!("has no method {}", consuming.split('(').next().unwrap()),
        );
    }
    assert_rejected(
        with_schema,
        r#"pub fn lower(card : @permissions.ScopeCard) -> Unit {
  ignore(@schema.to_value_as(card))
}
"#,
        "does not implement trait @golemcloud/golem_sdk/schema.IntoSchema",
    );
    assert_rejected(
        "  \"golemcloud/golem_sdk/permissions\",\n  \"card-holder-guest-client/client\" @client,",
        r#"pub async fn pass(card : @permissions.ScopeCard) -> Unit {
  @client.CardHolderClient::upsert().keep(card)
}
"#,
        "Expr Type Mismatch",
    );
    assert_rejected(
        "  \"golemcloud/golem_sdk/permissions\",\n  \"card-holder-guest-client/client\" @client,",
        r#"pub async fn attach(card : @permissions.PermissionCard) -> Unit {
  @client.CardHolderClient::upsert().set_default_scope_card(Some(card))
}
"#,
        "Expr Type Mismatch",
    );
}

#[test]
fn guest_mode_handles_helper_wrapper_and_local_name_collisions() {
    let agent_type = agent(
        "CollisionAgent",
        "moonbit",
        vec![
            field("client", SchemaType::string()),
            field("constructor-input", SchemaType::string()),
        ],
        vec![
            method(
                "drop",
                vec![
                    field("input", SchemaType::string()),
                    field("scheduled-at", SchemaType::string()),
                ],
                None,
            ),
            method("get-drop-2-invocation", vec![], None),
            method("agent-id", vec![], Some(SchemaType::string())),
            method("get-by-id", vec![], None),
        ],
        vec![],
        AgentMode::Durable,
    );
    let guest = generate_without_check(agent_type, MoonBitBridgeMode::GuestWasmRpc);
    let source = std::fs::read_to_string(guest.path().join("client/client.mbt")).unwrap();

    assert!(source.contains("pub async fn CollisionAgentClient::drop_2("));
    assert!(source.contains("pub async fn CollisionAgentClient::agent_id_2("));
    assert!(source.contains("pub async fn CollisionAgentClient::get_by_id_2("));
    assert!(
        source
            .contains("pub fn CollisionAgentClient::get_drop_2_invocation(id : @rpc.InvocationId)")
    );
    assert!(source.contains("pub async fn CollisionAgentClient::get_drop_2_invocation_2("));
    assert!(source.contains("client_2 : String"));
    assert!(source.contains("constructor_input_2 : String"));
    assert!(source.contains("input_2 : String"));
    assert!(source.contains("scheduled_at_2 : String"));

    let output = std::process::Command::new("moon")
        .arg("-C")
        .arg(guest.path())
        .arg("check")
        .arg("client")
        .arg("--target")
        .arg("wasm")
        .output()
        .expect("failed to run moon; is it installed?");
    assert!(
        output.status.success(),
        "guest moon check failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_mode_scoped_does_not_shadow_constructor_type_t() {
    let agent_type = agent(
        "ScopedTypeAgent",
        "moonbit",
        vec![field("config", ref_to("T"))],
        vec![],
        vec![def(
            "T",
            SchemaType::record(vec![named_field("value", SchemaType::string())]),
        )],
        AgentMode::Durable,
    );
    let guest = generate_without_check(agent_type, MoonBitBridgeMode::GuestWasmRpc);

    let output = std::process::Command::new("moon")
        .arg("-C")
        .arg(guest.path())
        .arg("check")
        .arg("client")
        .arg("--target")
        .arg("wasm")
        .output()
        .expect("failed to run moon; is it installed?");
    assert!(
        output.status.success(),
        "guest moon check failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_mode_accepts_numeric_agent_type_names() {
    let guest = generate_without_check(
        agent(
            "123",
            "typescript",
            vec![],
            vec![],
            vec![],
            AgentMode::Durable,
        ),
        MoonBitBridgeMode::GuestWasmRpc,
    );
    let manifest_path = guest.path().join("moon.mod");
    let manifest = std::fs::read_to_string(&manifest_path).unwrap();
    std::fs::write(
        manifest_path,
        manifest.replace(
            "name = \"123-guest-client\"",
            "name = \"numeric-agent-guest-client\"",
        ),
    )
    .unwrap();

    let output = std::process::Command::new("moon")
        .arg("-C")
        .arg(guest.path())
        .arg("check")
        .arg("client")
        .arg("--target")
        .arg("wasm")
        .output()
        .expect("failed to run moon; is it installed?");
    assert!(
        output.status.success(),
        "guest moon check failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn ephemeral_guest_client_offers_only_upsert() {
    let mut agent_type = agent(
        "EphemeralAgent",
        "moonbit",
        vec![],
        vec![
            method("ping", vec![], None),
            method(
                "echo",
                vec![field("message", SchemaType::string())],
                Some(SchemaType::string()),
            ),
        ],
        vec![],
        AgentMode::Ephemeral,
    );
    agent_type.config = vec![local_config(vec!["region"], SchemaType::string())];
    let guest = generate_without_check(agent_type, MoonBitBridgeMode::GuestWasmRpc);
    let source = std::fs::read_to_string(guest.path().join("client/client.mbt")).unwrap();

    assert!(
        source.contains(
            "pub async fn EphemeralAgentClient::upsert() -> EphemeralAgentClient raise {"
        )
    );
    assert!(source.contains("@rpc.AgentClient::upsert(\"EphemeralAgent\", constructor_input)"));
    assert!(!source.contains("EphemeralAgentClient::create("));
    assert!(!source.contains("EphemeralAgentClient::get_by_id("));
    assert!(!source.contains("EphemeralAgentClient::agent_id("));
    assert!(!source.contains("pub async fn[T] EphemeralAgentClient::scoped("));
    assert!(!source.contains("@rpc.AgentClient::create("));
    assert!(!source.contains("@rpc.AgentClient::get_by_id("));
    assert!(source.contains("-> @rpc.InvocationResult[Unit]"));
    assert!(source.contains("-> @rpc.InvocationResult[String]"));
    assert!(source.contains("-> @rpc.Invocation[Unit]"));
    assert!(source.contains("-> @rpc.Invocation[String]"));
    assert!(!source.contains("@rpc.InvocationMetadata"));
    assert!(!source.contains("Receipt"));
    assert!(source.contains("{ metadata: response.metadata, value: () }"));
    assert!(source.contains("let decoded ="));
    assert!(source.contains("{ metadata: response.metadata, value: decoded }"));

    let output = std::process::Command::new("moon")
        .arg("-C")
        .arg(guest.path())
        .arg("check")
        .arg("client")
        .arg("--target")
        .arg("wasm")
        .output()
        .expect("failed to run moon; is it installed?");
    assert!(
        output.status.success(),
        "guest moon check failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn ephemeral_guest_methods_keep_names_of_absent_lifecycle_helpers() {
    let mut agent_type = agent(
        "EphemeralCollisionAgent",
        "moonbit",
        vec![],
        vec![
            method("create", vec![], None),
            method("get-by-id", vec![], None),
            method("agent-id", vec![], None),
            method("scoped", vec![], None),
        ],
        vec![],
        AgentMode::Ephemeral,
    );
    agent_type.config = vec![AgentConfigDeclarationSchema {
        source: AgentConfigSource::Local,
        default_value: None,
        path: vec!["region".into()],
        value_type: SchemaType::string(),
    }];
    let guest = generate_without_check(agent_type, MoonBitBridgeMode::GuestWasmRpc);
    let source = std::fs::read_to_string(guest.path().join("client/client.mbt")).unwrap();
    let expected_methods = [
        "pub async fn EphemeralCollisionAgentClient::create(self : EphemeralCollisionAgentClient, scope_card? : @permissions.ScopeCard)",
        "pub async fn EphemeralCollisionAgentClient::get_by_id(self : EphemeralCollisionAgentClient, scope_card? : @permissions.ScopeCard)",
        "pub async fn EphemeralCollisionAgentClient::agent_id(self : EphemeralCollisionAgentClient, scope_card? : @permissions.ScopeCard)",
        "pub async fn EphemeralCollisionAgentClient::scoped(self : EphemeralCollisionAgentClient, scope_card? : @permissions.ScopeCard)",
    ];
    let missing = expected_methods
        .iter()
        .filter(|method| !source.contains(**method))
        .copied()
        .collect::<Vec<_>>();

    assert!(
        missing.is_empty(),
        "methods were renamed despite the colliding lifecycle helpers being absent: {missing:?}\n{source}"
    );
}

#[test]
fn schema_graph_literal_moon_executes_and_round_trips_through_wit() {
    let graph = exhaustive_schema_graph();
    let (node_count, root, defs) = canonical_carrier_shape();
    let dir = TempDir::new().unwrap();
    let sdk_path = workspace_root().unwrap().join("sdks/moonbit/golem_sdk");
    std::fs::create_dir(dir.path().join("client")).unwrap();
    let mut overrides = golem_cli::sdk_overrides::SdkOverrides::default();
    overrides.moonbit_sdk_path = Some(sdk_path.to_string_lossy().into_owned());
    std::fs::write(
        dir.path().join("moon.mod"),
        format!("name = \"schema-graph-literal-check\"\nversion = \"0.0.0\"\npreferred_target = \"wasm\"\nimport {{\n  {},\n}}\n", golem_cli::sdk_overrides::SdkOverrides::default().moonbit_sdk_dep()),
    )
    .unwrap();
    std::fs::write(dir.path().join("moon.work"), overrides.moonbit_workspace()).unwrap();
    std::fs::write(
        dir.path().join("client/moon.pkg"),
        "import {\n  \"golemcloud/golem_sdk/schema_model\" @model,\n  \"golemcloud/golem_sdk/interface/golem/core/types\" @types,\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("client/literal.mbt"),
        format!(
            "pub fn emitted_graph() -> @model.SchemaGraph {{\n  {}\n}}\n",
            emit_schema_graph_literal(&graph)
        ),
    )
    .unwrap();
    let def_assertions = defs
        .iter()
        .map(|(id, body)| {
            format!("  assert_true(wire.defs.any(def => def.id == {id:?} && def.body == {body}))")
        })
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(
        dir.path().join("client/literal_test.mbt"),
        format!(
            "test \"emitted graph matches canonical WIT carrier shape and round-trips\" {{\n  let graph = emitted_graph()\n  let wire = @model.schema_graph_to_wit(graph)\n  assert_eq(wire.type_nodes.length(), {node_count})\n  assert_eq(wire.root, {root})\n  assert_eq(wire.defs.length(), {})\n{def_assertions}\n  assert_eq(@model.schema_graph_from_wit(wire), emitted_graph())\n}}\n",
            defs.len()
        ),
    )
    .unwrap();

    let output = std::process::Command::new("moon")
        .arg("-C")
        .arg(dir.path())
        .arg("test")
        .arg("client")
        .arg("--target")
        .arg("wasm")
        .output()
        .expect("failed to run moon; is it installed?");
    assert!(
        output.status.success(),
        "schema graph literal MoonBit test failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_mode_moon_checks_result_nested_in_list() {
    let nested = def(
        "nested",
        SchemaType::record(vec![named_field(
            "results",
            SchemaType::list(SchemaType::result(ResultSpec {
                ok: Some(Box::new(SchemaType::string())),
                err: Some(Box::new(SchemaType::u32())),
            })),
        )]),
    );
    let agent = agent(
        "NestedResultAgent",
        "moonbit",
        vec![field("value", ref_to("nested"))],
        vec![],
        vec![nested],
        AgentMode::Durable,
    );
    let guest = generate_without_check(agent, MoonBitBridgeMode::GuestWasmRpc);

    let output = std::process::Command::new("moon")
        .arg("-C")
        .arg(guest.path())
        .arg("check")
        .arg("client")
        .arg("--target")
        .arg("wasm")
        .output()
        .expect("failed to run moon; is it installed?");

    assert!(
        output.status.success(),
        "guest moon check failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn native_json_clients_compile_in_both_modes() {
    let agent = crate::bridge_gen::fixtures::json_agent("moonbit");
    let external = GeneratedPackage::new(agent.clone());
    external.test_native();
    let guest = generate_without_check(agent, MoonBitBridgeMode::GuestWasmRpc);
    moon_check_wasm(guest.path());
}

#[test]
fn a2a_handler_clients_compile_in_both_modes() {
    let agent = crate::bridge_gen::fixtures::a2a_handler_agent("moonbit");
    let external = GeneratedPackage::new(agent.clone());
    external.test_native();
    let guest = generate_without_check(agent, MoonBitBridgeMode::GuestWasmRpc);
    moon_check_wasm(guest.path());
}

fn uuid_agent() -> AgentTypeSchema {
    let ids = def(
        "ids",
        SchemaType::record(vec![
            named_field("primary", SchemaType::uuid()),
            named_field("secondary", SchemaType::option(SchemaType::uuid())),
            named_field("all", SchemaType::list(SchemaType::uuid())),
        ]),
    );
    agent(
        "UuidAgent",
        "moonbit",
        vec![field("owner", SchemaType::uuid())],
        vec![
            method(
                "lookup",
                vec![field("id", SchemaType::uuid()), field("ids", ref_to("ids"))],
                Some(SchemaType::option(SchemaType::uuid())),
            ),
            method("current", vec![], Some(SchemaType::uuid())),
            method("everything", vec![], Some(ref_to("ids"))),
        ],
        vec![ids],
        AgentMode::Durable,
    )
}

#[test]
fn external_uuid_agent_compiles_and_uses_the_runtime_uuid_type() {
    let pkg = GeneratedPackage::new(uuid_agent());
    let client = pkg.client_source();
    assert!(client.contains("owner : @runtime.Uuid"));
    assert!(client.contains("id : @runtime.Uuid"));
    assert!(client.contains("-> @runtime.Uuid? raise {"));
    assert!(client.contains("-> @runtime.Uuid raise {"));
    assert!(client.contains("primary : @runtime.Uuid"));
    assert!(client.contains("secondary : @runtime.Uuid?"));
    assert!(client.contains("all : Array[@runtime.Uuid]"));
    assert!(client.contains("get_by_id(agent_id : @runtime.AgentId)"));
    pkg.test_native();
}

#[test]
fn guest_uuid_agent_compiles_and_uses_the_sdk_uuid_type() {
    let guest = generate_without_check(uuid_agent(), MoonBitBridgeMode::GuestWasmRpc);
    let client = std::fs::read_to_string(guest.path().join("client/client.mbt")).unwrap();
    assert!(client.contains("owner : @schema.Uuid"));
    assert!(client.contains("id : @schema.Uuid"));
    assert!(client.contains("primary : @schema.Uuid"));
    assert!(client.contains("get_by_id(agent_id : @schema.AgentId)"));
    assert!(client.contains("-> @schema.Uuid? {"));
    assert!(client.contains(".to_wit())"));
    assert!(client.contains("@schema.Uuid::from_wit(match "));
    assert!(!client.contains("@types.Uuid"));
    moon_check_wasm(guest.path());
}

#[test]
fn guest_mode_moon_checks_unstructured_text_codec() {
    let media = def(
        "media",
        SchemaType::record(vec![named_field(
            "body",
            unstructured_text_schema_type(TextRestrictions::default()),
        )]),
    );
    let agent = agent(
        "MediaAgent",
        "moonbit",
        vec![field("value", ref_to("media"))],
        vec![],
        vec![media],
        AgentMode::Durable,
    );
    let guest = generate_without_check(agent, MoonBitBridgeMode::GuestWasmRpc);

    let output = std::process::Command::new("moon")
        .arg("-C")
        .arg(guest.path())
        .arg("check")
        .arg("client")
        .arg("--target")
        .arg("wasm")
        .output()
        .expect("failed to run moon; is it installed?");

    assert!(
        output.status.success(),
        "guest moon check failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_mode_unstructured_text_encoder_leaves_language_restrictions_to_the_server() {
    let media = def(
        "media",
        SchemaType::record(vec![named_field(
            "body",
            unstructured_text_schema_type(TextRestrictions {
                languages: Some(vec!["en".into()]),
                ..Default::default()
            }),
        )]),
    );
    let agent = agent(
        "MediaAgent",
        "moonbit",
        vec![field("value", ref_to("media"))],
        vec![],
        vec![media],
        AgentMode::Durable,
    );
    let guest = generate_without_check(agent, MoonBitBridgeMode::GuestWasmRpc);
    std::fs::write(
        guest.path().join("client/unstructured_wbtest.mbt"),
        r#"test "unstructured text encoder leaves language restrictions to the server" {
  ignore(encode_Media({ body: Inline("bonjour", Some("fr")) }))
}
"#,
    )
    .unwrap();

    let output = std::process::Command::new("moon")
        .arg("-C")
        .arg(guest.path())
        .arg("test")
        .arg("client")
        .arg("--target")
        .arg("wasm")
        .output()
        .expect("failed to run moon; is it installed?");
    assert!(
        output.status.success(),
        "guest moon test failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_mode_preserves_union_tags_and_moon_checks_multimodal_datetime() {
    let tagged = def(
        "tagged",
        SchemaType::union(UnionSpec {
            branches: vec![
                UnionBranch {
                    tag: "@runtime.BridgeError".into(),
                    body: SchemaType::string(),
                    discriminator: DiscriminatorRule::Prefix {
                        prefix: "error:".into(),
                    },
                    metadata: MetadataEnvelope::default(),
                },
                UnionBranch {
                    tag: "@runtime.SchemaValue".into(),
                    body: SchemaType::string(),
                    discriminator: DiscriminatorRule::Prefix {
                        prefix: "value:".into(),
                    },
                    metadata: MetadataEnvelope::default(),
                },
            ],
        }),
    );
    let agent = agent(
        "TaggedAgent",
        "moonbit",
        vec![
            field("tagged", ref_to("tagged")),
            field(
                "media",
                multimodal(vec![("captured-at", SchemaType::datetime())]),
            ),
        ],
        vec![],
        vec![tagged],
        AgentMode::Durable,
    );
    let guest = generate_without_check(agent, MoonBitBridgeMode::GuestWasmRpc);
    let source = std::fs::read_to_string(guest.path().join("client/client.mbt")).unwrap();
    assert!(source.contains("\"@runtime.BridgeError\""));
    assert!(source.contains("\"@runtime.SchemaValue\""));

    let output = std::process::Command::new("moon")
        .arg("-C")
        .arg(guest.path())
        .arg("check")
        .arg("client")
        .arg("--target")
        .arg("wasm")
        .output()
        .expect("failed to run moon; is it installed?");
    assert!(
        output.status.success(),
        "guest moon check failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_mode_moon_checks_referenced_unstructured_codecs_with_distinct_restrictions() {
    let text = def(
        "localized-text",
        unstructured_text_schema_type(TextRestrictions {
            languages: Some(vec!["en".into(), "de".into()]),
            ..Default::default()
        }),
    );
    let binary = def(
        "png-image",
        unstructured_binary_schema_type(BinaryRestrictions {
            mime_types: Some(vec!["image/png".into()]),
            ..Default::default()
        }),
    );
    let media = def(
        "media",
        SchemaType::record(vec![
            named_field("caption", ref_to("localized-text")),
            named_field("image", ref_to("png-image")),
        ]),
    );
    let agent = agent(
        "MediaAgent",
        "moonbit",
        vec![field("value", ref_to("media"))],
        vec![],
        vec![text, binary, media],
        AgentMode::Durable,
    );
    let guest = generate_without_check(agent, MoonBitBridgeMode::GuestWasmRpc);
    let source = std::fs::read_to_string(guest.path().join("client/client.mbt")).unwrap();
    assert!(source.contains("guest_decode_unstructured_text(fields[0])"));
    assert!(source.contains("guest_decode_unstructured_binary(fields[1])"));

    let output = std::process::Command::new("moon")
        .arg("-C")
        .arg(guest.path())
        .arg("check")
        .arg("client")
        .arg("--target")
        .arg("wasm")
        .output()
        .expect("failed to run moon; is it installed?");
    assert!(
        output.status.success(),
        "guest moon check failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_mode_fixed_list_encoder_rejects_wrong_length() {
    let fixed = def(
        "fixed",
        SchemaType::record(vec![named_field(
            "values",
            SchemaType::fixed_list(SchemaType::u32(), 2),
        )]),
    );
    let agent = agent(
        "FixedAgent",
        "moonbit",
        vec![field("value", ref_to("fixed"))],
        vec![],
        vec![fixed],
        AgentMode::Durable,
    );
    let guest = generate_without_check(agent, MoonBitBridgeMode::GuestWasmRpc);
    std::fs::write(
        guest.path().join("client/fixed_wbtest.mbt"),
        r#"test "fixed-list length is checked" {
  try encode_Fixed({ values: [1U] }) catch {
    CodecError(_) => ()
    _ => fail("expected CodecError")
  } noraise {
    _ => fail("expected CodecError")
  }
}
"#,
    )
    .unwrap();

    let output = std::process::Command::new("moon")
        .arg("-C")
        .arg(guest.path())
        .arg("test")
        .arg("client")
        .arg("--target")
        .arg("wasm")
        .output()
        .expect("failed to run moon; is it installed?");
    assert!(
        output.status.success(),
        "guest moon test failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_mode_narrow_integer_encoder_rejects_out_of_range_value() {
    let narrow = def(
        "narrow",
        SchemaType::record(vec![named_field("value", SchemaType::s8())]),
    );
    let agent = agent(
        "NarrowAgent",
        "moonbit",
        vec![field("value", ref_to("narrow"))],
        vec![],
        vec![narrow],
        AgentMode::Durable,
    );
    let guest = generate_without_check(agent, MoonBitBridgeMode::GuestWasmRpc);
    std::fs::write(
        guest.path().join("client/narrow_wbtest.mbt"),
        r#"test "s8 range is checked" {
  try encode_Narrow({ value: 128 }) catch {
    CodecError(_) => ()
    _ => fail("expected CodecError for an out-of-range s8")
  } noraise {
    _ => fail("expected CodecError for an out-of-range s8")
  }
}
"#,
    )
    .unwrap();

    let output = std::process::Command::new("moon")
        .arg("-C")
        .arg(guest.path())
        .arg("test")
        .arg("client")
        .arg("--target")
        .arg("wasm")
        .output()
        .expect("failed to run moon; is it installed?");
    assert!(
        output.status.success(),
        "guest moon test failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_mode_narrow_integer_decoder_rejects_out_of_range_values() {
    let narrow = def(
        "narrow",
        SchemaType::record(vec![
            named_field("s8_value", SchemaType::s8()),
            named_field("s16_value", SchemaType::s16()),
            named_field("u16_value", SchemaType::u16()),
        ]),
    );
    let agent = agent(
        "NarrowAgent",
        "moonbit",
        vec![field("value", ref_to("narrow"))],
        vec![],
        vec![narrow],
        AgentMode::Durable,
    );
    let guest = generate_without_check(agent, MoonBitBridgeMode::GuestWasmRpc);
    std::fs::write(
        guest.path().join("client/narrow_decode_wbtest.mbt"),
        r#"fn assert_decode_rejected(value : @model.SchemaValue) -> Unit raise {
  try decode_Narrow(value) catch {
    CodecError(_) => ()
    _ => fail("expected CodecError for an out-of-range narrow integer")
  } noraise {
    _ => fail("expected CodecError for an out-of-range narrow integer")
  }
}

test "s8 decoder enforces schema range" {
  assert_decode_rejected(Record([S8(128), S16(0), U16(0)]))
}

test "s16 decoder enforces schema range" {
  assert_decode_rejected(Record([S8(0), S16(-32769), U16(0)]))
}

test "u16 decoder enforces schema range" {
  assert_decode_rejected(Record([S8(0), S16(0), U16(65536)]))
}
"#,
    )
    .unwrap();

    let output = std::process::Command::new("moon")
        .arg("-C")
        .arg(guest.path())
        .arg("test")
        .arg("client")
        .arg("--target")
        .arg("wasm")
        .output()
        .expect("failed to run moon; is it installed?");
    assert!(
        output.status.success(),
        "guest moon test failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// An agent whose constructor and methods exercise every schema type kind the
/// MoonBit bridge supports: all scalars, option/list/fixed-list/map/tuple
/// (including a 1-tuple), result (typed and unit), record, enum, variant,
/// flags, and a recursive type.
fn kitchen_sink_agent() -> AgentTypeSchema {
    let tree = def(
        "tree",
        SchemaType::record(vec![
            named_field("label", SchemaType::string()),
            named_field("children", SchemaType::list(ref_to("tree"))),
        ]),
    );
    let perms = def(
        "perms",
        SchemaType::flags(vec!["read".into(), "write".into(), "exec".into()]),
    );
    let shape = def(
        "shape",
        SchemaType::variant(vec![
            variant_case("circle", Some(SchemaType::f64())),
            variant_case(
                "rect",
                Some(SchemaType::tuple(vec![
                    SchemaType::f64(),
                    SchemaType::f64(),
                ])),
            ),
            variant_case("nothing", None),
        ]),
    );
    let color = def(
        "color",
        SchemaType::r#enum(vec!["red".into(), "green".into(), "blue".into()]),
    );
    let kitchen = def(
        "kitchen",
        SchemaType::record(vec![
            named_field("b", SchemaType::bool()),
            named_field("i8", SchemaType::s8()),
            named_field("i16", SchemaType::s16()),
            named_field("i32", SchemaType::s32()),
            named_field("i64", SchemaType::s64()),
            named_field("u8", SchemaType::u8()),
            named_field("u16", SchemaType::u16()),
            named_field("u32", SchemaType::u32()),
            named_field("u64", SchemaType::u64()),
            named_field("f32", SchemaType::f32()),
            named_field("f64", SchemaType::f64()),
            named_field("ch", SchemaType::char()),
            named_field("s", SchemaType::string()),
            named_field("dt", SchemaType::datetime()),
            named_field("dur", SchemaType::duration()),
            named_field(
                "opt",
                SchemaType::option(SchemaType::option(SchemaType::u32())),
            ),
            named_field("lst", SchemaType::list(SchemaType::string())),
            named_field("fixed", SchemaType::fixed_list(SchemaType::u32(), 3)),
            named_field(
                "m",
                SchemaType::map(SchemaType::string(), SchemaType::u32()),
            ),
            named_field(
                "tup",
                SchemaType::tuple(vec![
                    SchemaType::u32(),
                    SchemaType::string(),
                    SchemaType::bool(),
                ]),
            ),
            named_field("single_tup", SchemaType::tuple(vec![SchemaType::u32()])),
            named_field(
                "res",
                SchemaType::result(ResultSpec {
                    ok: Some(Box::new(SchemaType::string())),
                    err: Some(Box::new(SchemaType::u32())),
                }),
            ),
            named_field(
                "res_unit",
                SchemaType::result(ResultSpec {
                    ok: None,
                    err: None,
                }),
            ),
            named_field("col", ref_to("color")),
            named_field("perms", ref_to("perms")),
            named_field("shape", ref_to("shape")),
            named_field("tree", ref_to("tree")),
        ]),
    );
    agent(
        "KitchenAgent",
        "moonbit",
        vec![field("config", ref_to("kitchen"))],
        vec![
            method(
                "roundtrip",
                vec![field("input", ref_to("kitchen"))],
                Some(ref_to("kitchen")),
            ),
            method("get-shape", vec![], Some(ref_to("shape"))),
            method("noop", vec![], None),
        ],
        vec![tree, perms, shape, color, kitchen],
        AgentMode::Durable,
    )
}

// --- Compile tests (one shared generated+checked module per fixture) --------

#[test_dep(scope = PerWorker, tagged_as = "single_agent")]
fn moonbit_single_agent() -> GeneratedPackage {
    GeneratedPackage::new(single_agent_wrapper_types()[0].clone())
}

#[test_dep(scope = PerWorker, tagged_as = "multi_agent_1")]
fn moonbit_multi_agent_1() -> GeneratedPackage {
    GeneratedPackage::new(multi_agent_wrapper_2_types()[0].clone())
}

#[test_dep(scope = PerWorker, tagged_as = "multi_agent_2")]
fn moonbit_multi_agent_2() -> GeneratedPackage {
    GeneratedPackage::new(multi_agent_wrapper_2_types()[1].clone())
}

#[test_dep(scope = PerWorker, tagged_as = "counter_agent")]
fn moonbit_counter_agent() -> GeneratedPackage {
    GeneratedPackage::new(counter_agent())
}

#[test_dep(scope = PerWorker, tagged_as = "kitchen_sink")]
fn moonbit_kitchen_sink() -> GeneratedPackage {
    GeneratedPackage::new(kitchen_sink_agent())
}

#[test]
fn single_agent_compiles(#[tagged_as("single_agent")] _pkg: &GeneratedPackage) {}

#[test]
fn multi_agent_1_compiles(#[tagged_as("multi_agent_1")] _pkg: &GeneratedPackage) {}

#[test]
fn multi_agent_2_compiles(#[tagged_as("multi_agent_2")] _pkg: &GeneratedPackage) {}

#[test]
fn counter_agent_compiles(#[tagged_as("counter_agent")] _pkg: &GeneratedPackage) {}

#[test]
fn kitchen_sink_compiles(#[tagged_as("kitchen_sink")] _pkg: &GeneratedPackage) {}

// --- Structural assertions on the generated sources -------------------------

#[test]
fn generated_project_layout_is_correct(#[tagged_as("counter_agent")] pkg: &GeneratedPackage) {
    let dir = pkg.module_dir();

    let manifest = std::fs::read_to_string(dir.join("moon.mod")).unwrap();
    assert!(manifest.contains("name = \"counter-agent-client\""));
    assert!(manifest.contains("preferred_target = \"native\""));
    assert!(manifest.contains("\"moonbitlang/async@0.22.11\""));

    for runtime_file in [
        "schema_value.mbt",
        "json_codec.mbt",
        "config.mbt",
        "errors.mbt",
        "helpers.mbt",
        "ids.mbt",
        "protocol.mbt",
        "bridge.mbt",
        "unstructured.mbt",
        "moon.pkg",
    ] {
        assert!(
            dir.join("runtime").join(runtime_file).exists(),
            "runtime file {runtime_file} is missing"
        );
    }

    let client_pkg = std::fs::read_to_string(dir.join("client/moon.pkg")).unwrap();
    assert!(client_pkg.contains("\"counter-agent-client/runtime\" @runtime"));

    let client = pkg.client_source();
    assert!(client.contains("pub struct CounterAgent {"));
    assert!(client.contains("resolved : @runtime.ResolvedAgent"));
    assert!(client.contains("\"CounterAgent\""));
}

#[test]
fn generates_named_type_definitions(#[tagged_as("multi_agent_1")] pkg: &GeneratedPackage) {
    let client = pkg.client_source();

    // enum Color -> enum with payload-less cases.
    assert!(client.contains("pub(all) enum Color {"));
    assert!(client.contains("Red"));
    assert!(client.contains("Green"));
    assert!(client.contains("Blue"));

    // record Person -> struct with mapped field types (kebab-case -> snake_case,
    // u32 -> UInt, optional -> `?`, nested ref -> generated type name).
    assert!(client.contains("pub(all) struct Person {"));
    assert!(client.contains("first_name : String"));
    assert!(client.contains("age : UInt?"));
    assert!(client.contains("eye_color : Color"));

    // variant Location -> enum with payload-carrying and payload-less cases.
    assert!(client.contains("pub(all) enum Location {"));
    assert!(client.contains("Home(String)"));
    assert!(client.contains("Unknown"));
}

#[test]
fn generates_codecs_for_named_types(#[tagged_as("multi_agent_1")] pkg: &GeneratedPackage) {
    let client = pkg.client_source();

    // enum Color: positional case index encode / decode.
    assert!(client.contains("pub fn encode_Color(value : Color) -> @runtime.SchemaValue {"));
    assert!(client.contains("Color::Red => @runtime.EnumValue(0)"));
    assert!(client.contains("pub fn decode_Color(value : @runtime.SchemaValue) -> Color raise {"));
    assert!(client.contains("@runtime.as_enum(value)"));

    // record Person: positional fields, nested enum delegating to its codec,
    // optional u32 through the runtime accessors.
    assert!(client.contains("let fields = @runtime.as_record(value)"));
    assert!(client.contains("let f3 = encode_Color(value.eye_color)"));
    assert!(client.contains("let f3 = decode_Color(fields[3])"));
    assert!(client.contains("@runtime.U32Value"));
    assert!(client.contains("@runtime.as_u32"));

    // variant Location: case index + payload encode / decode.
    assert!(client.contains("@runtime.VariantValue(0, Some(vp))"));
    assert!(client.contains("@runtime.as_variant(value)"));
    assert!(client.contains("Location::Unknown"));
}

#[test]
fn generates_client_surface(#[tagged_as("multi_agent_1")] pkg: &GeneratedPackage) {
    let client = pkg.client_source();

    // Configuration + identity accessors delegating to the runtime.
    assert!(client.contains(
        "pub fn Agent1::configure(server : @runtime.GolemServer, app_name : String, env_name : String, reconnect? : @runtime.ReconnectPolicy = @runtime.default_reconnect_policy) -> Unit {"
    ));
    assert!(client.contains("@runtime.configure(server, app_name, env_name, reconnect~)"));
    assert!(
        client.contains("pub async fn Agent1::agent_id(self : Agent1) -> @runtime.AgentId raise {")
    );
    assert!(client.contains("@runtime.agent_id(self.resolved)"));

    // Durable constructors.
    assert!(client.contains("pub fn Agent1::upsert("));
    assert!(client.contains(
        "@runtime.ResolvedAgent::new(configuration, \"agent1\", parameters=Some(parameters), target=None)"
    ));
    assert!(client.contains("pub async fn Agent1::create("));
    assert!(client.contains("keyed? : Bool = false"));
    assert!(client.contains("env? : Array[(String, String)] = []"));
    assert!(client.contains(
        "@runtime.create_agent(configuration, \"agent1\", parameters, keyed~, config=agent_config, env~)"
    ));
    assert!(
        client.contains(
            "pub async fn Agent1::get_by_id(agent_id : @runtime.AgentId) -> Agent1 raise {"
        )
    );
    assert!(client.contains("@runtime.get_agent(configuration, \"agent1\", agent_id)"));

    // Per-method await / trigger / schedule wrappers, with the await result
    // decoded through the named-type codec.
    assert!(client.contains("pub async fn Agent1::f1(self : Agent1) -> Location raise {"));
    assert!(
        client
            .contains("@runtime.invoke_agent(self.resolved, \"f1\", parameters, \"await\", None)")
    );
    assert!(client.contains("decode_Location(value)"));
    assert!(
        client.contains(".encode(value))"),
        "generated REST result must be validated against its local expected schema:\n{client}"
    );
    assert!(client.contains("pub async fn Agent1::trigger_f1(self : Agent1) -> Unit raise {"));
    assert!(
        client.contains(
            "@runtime.invoke_agent(self.resolved, \"f1\", parameters, \"schedule\", None)"
        )
    );
    assert!(client.contains(
        "pub async fn Agent1::schedule_f1(self : Agent1, when : String) -> Unit raise {"
    ));
    assert!(client.contains(
        "@runtime.invoke_agent(self.resolved, \"f1\", parameters, \"schedule\", Some(when))"
    ));
}

#[test]
fn ephemeral_agent_offers_only_upsert() {
    let pkg = GeneratedPackage::new(agent(
        "EphemeralAgent",
        "moonbit",
        vec![field("name", SchemaType::string())],
        vec![method("ping", vec![], None)],
        vec![],
        AgentMode::Ephemeral,
    ));
    let client = pkg.client_source();

    assert!(
        client.contains("pub fn EphemeralAgent::upsert(name : String) -> EphemeralAgent raise {")
    );
    assert!(!client.contains("EphemeralAgent::create("));
    assert!(!client.contains("EphemeralAgent::get_by_id("));
    assert!(!client.contains("EphemeralAgent::agent_id("));
    assert!(!client.contains("@runtime.create_agent("));
    assert!(!client.contains("@runtime.get_agent("));
    assert!(client.contains("-> @runtime.InvocationResponse[Unit] raise"));
    assert!(client.contains("-> @runtime.InvocationReceipt raise"));
    assert!(client.contains("idempotency_key: result.idempotency_key"));
}

/// Method names that are MoonBit keywords, fields whose names need
/// snake_case/keyword escaping, and parameters that collide with the generated
/// internal locals are all disambiguated so the generated client still compiles.
#[test]
fn client_surface_handles_reserved_and_keyword_names() {
    let pkg = GeneratedPackage::new(agent(
        "HygieneAgent",
        // Same-language so identifiers are only keyword/illegal-escaped, which
        // exercises the reserved-name disambiguation on its own.
        "moonbit",
        vec![
            field("configuration", SchemaType::string()),
            field("parameters", SchemaType::string()),
            field("type", SchemaType::string()),
        ],
        vec![
            // A keyword-named method whose parameters collide with method
            // internals (`when` synthetic param, `self`/`result`/`value`
            // locals, the `f0` record local) and include a keyword.
            method(
                "match",
                vec![
                    field("when", SchemaType::string()),
                    field("self", SchemaType::string()),
                    field("result", SchemaType::string()),
                    field("f0", SchemaType::string()),
                    field("type", SchemaType::string()),
                ],
                None,
            ),
        ],
        vec![],
        AgentMode::Durable,
    ));
    let client = pkg.client_source();

    // Keyword method name is escaped with a trailing underscore.
    assert!(client.contains("pub async fn HygieneAgent::match_(self : HygieneAgent"));
    // Keyword parameters/fields are escaped with a trailing underscore (`self`
    // is a keyword, so the user's `self` parameter becomes `self_`).
    assert!(client.contains("type_ : String"));
    assert!(client.contains("self_ : String"));
    // Parameters colliding with internal locals are renamed; the synthetic
    // `when` parameter of schedule keeps its name while the user's `when`
    // parameter is bumped.
    assert!(client.contains("when : String"));
    assert!(client.contains("when_2 : String"));
    assert!(client.contains("result_2 : String"));
    assert!(client.contains("f0_2 : String"));
    // Constructor parameters colliding with internal locals are renamed too.
    assert!(client.contains("configuration_2 : String"));
    assert!(client.contains("parameters_2 : String"));
}

#[test]
fn method_wrapper_names_are_deconflicted() {
    // Method names that normalize to the same MoonBit identifier, or that
    // collide with another method's generated `trigger_`/`schedule_` wrapper,
    // must still produce a module that compiles (no duplicate definitions).
    let pkg = GeneratedPackage::new(agent(
        "CollidingAgent",
        "moonbit",
        vec![field("name", SchemaType::string())],
        vec![
            // `foo-bar` and `foo_bar` both normalize to `foo_bar`.
            method("foo-bar", vec![], Some(SchemaType::string())),
            method("foo_bar", vec![], Some(SchemaType::string())),
            // `foo` generates `trigger_foo`/`schedule_foo`; `trigger-foo` and
            // `schedule-foo` would otherwise clash with those wrappers.
            method("foo", vec![], None),
            method("trigger-foo", vec![], None),
            method("schedule-foo", vec![], None),
        ],
        vec![],
        AgentMode::Durable,
    ));
    let client = pkg.client_source();

    // The two `foo_bar`-normalizing methods get distinct await wrappers.
    assert!(client.contains("pub async fn CollidingAgent::foo_bar(self : CollidingAgent"));
    assert!(client.contains("pub async fn CollidingAgent::foo_bar_2(self : CollidingAgent"));
    // `foo`'s generated wrappers and the `trigger-foo`/`schedule-foo` await
    // methods coexist without colliding (bumped to a `_2` suffix).
    assert!(client.contains("pub async fn CollidingAgent::trigger_foo(self : CollidingAgent"));
    assert!(client.contains("pub async fn CollidingAgent::trigger_foo_2(self : CollidingAgent"));
    assert!(client.contains("pub async fn CollidingAgent::schedule_foo_2(self : CollidingAgent"));
}

// --- MoonBit identifier escaping -------------------------------------------

#[test]
fn term_idents_are_snake_case_and_keyword_escaped() {
    // Cross-language: kebab/camel WIT names become snake_case.
    assert_eq!(to_moonbit_term_ident("first-name", false), "first_name");
    assert_eq!(to_moonbit_term_ident("firstName", false), "first_name");
    // Same-language: already MoonBit-cased, only escaping is applied.
    assert_eq!(to_moonbit_term_ident("first_name", true), "first_name");
    assert_eq!(to_moonbit_term_ident("type", true), "type_");
    assert_eq!(to_moonbit_term_ident("match", true), "match_");
}

#[test]
fn constructor_idents_are_upper_camel_and_deconflicted() {
    assert_eq!(
        to_moonbit_constructor_ident("shape-circle", false),
        "ShapeCircle"
    );
    assert_eq!(to_moonbit_constructor_ident("some", false), "Some_");
    assert_eq!(to_moonbit_constructor_ident("ok", false), "Ok_");
    assert_eq!(to_moonbit_constructor_ident("none", false), "None_");
}

#[test]
fn unique_idents_disambiguate_against_each_other_and_reserved() {
    assert_eq!(
        unique_idents(vec!["a".into(), "a".into(), "b".into()]),
        vec!["a".to_string(), "a_2".to_string(), "b".to_string()]
    );
    assert_eq!(
        unique_idents_with_reserved(vec!["self".into()], &["self"]),
        vec!["self_2".to_string()]
    );
}

// --- MoonBitTypeName casing -------------------------------------------------

#[test]
fn type_names_are_upper_camel_case() {
    let name = MoonBitTypeName::from_owner_and_name(None::<&str>, "all-primitives", false);
    assert_eq!(name.to_string(), "AllPrimitives");

    let owned = MoonBitTypeName::from_owner_and_name(Some("my-mod"), "the-type", false);
    assert_eq!(owned.to_string(), "MyModTheType");

    let segmented = MoonBitTypeName::from_segments(["foo", "bar-baz"], false);
    assert_eq!(segmented.to_string(), "FooBarBaz");
}

#[test]
fn test_type_naming_moonbit_rust_foo_agent() {
    test_type_naming::<MoonBitTypeName>(GuestLanguage::Rust, "FooAgent");
}

#[test]
fn test_type_naming_moonbit_ts_foo_agent() {
    test_type_naming::<MoonBitTypeName>(GuestLanguage::TypeScript, "FooAgent");
}

// --- Config override constructors -------------------------------------------

#[test]
fn config_constructors_are_generated() {
    let mut agent_type = agent(
        "ConfigAgent",
        "moonbit",
        vec![field("name", SchemaType::string())],
        vec![method("ping", vec![], None)],
        vec![],
        AgentMode::Durable,
    );
    agent_type.config = vec![
        AgentConfigDeclarationSchema {
            source: AgentConfigSource::Local,
            default_value: None,
            path: vec!["api-key".to_string()],
            value_type: SchemaType::string(),
        },
        AgentConfigDeclarationSchema {
            source: AgentConfigSource::Local,
            default_value: None,
            path: vec!["max".to_string(), "retries".to_string()],
            value_type: SchemaType::u32(),
        },
        // A secret-sourced config must not be exposed as an override parameter.
        AgentConfigDeclarationSchema {
            source: AgentConfigSource::Secret,
            default_value: None,
            path: vec!["secret".to_string()],
            value_type: SchemaType::string(),
        },
    ];
    let pkg = GeneratedPackage::new(agent_type);
    let client = pkg.client_source();

    // `create` takes the constructor parameters, `keyed`, one optional label
    // per *local* config named config_<path_snake>, and `env`. The
    // secret-sourced config is not exposed.
    assert!(client.contains(
        "pub async fn ConfigAgent::create(name : String, keyed? : Bool = false, config_api_key? : String, config_max_retries? : UInt, env? : Array[(String, String)] = []) -> ConfigAgent raise {"
    ));
    assert!(!client.contains("config_secret"));
    // `upsert` takes no config overrides.
    assert!(client.contains("pub fn ConfigAgent::upsert(name : String) -> ConfigAgent raise {"));
    // Config entries are built from Some values, preserving the original path.
    assert!(client.contains("let agent_config : Array[@runtime.AgentConfigEntry] = []"));
    assert!(client.contains("agent_config.push(@runtime.AgentConfigEntry::{ path: [\"api-key\"]"));
    assert!(client.contains(".encode_application(cfg0)"));
    assert!(client.contains("path: [\"max\", \"retries\"]"));
    assert!(client.contains("None => ()"));
    // create_agent receives the built config array, `keyed` and `env`.
    assert!(client.contains(
        "@runtime.create_agent(configuration, \"ConfigAgent\", parameters, keyed~, config=agent_config, env~)"
    ));
    // Every create pins its ID and fingerprint without retaining the constructor.
    assert!(client.contains("parameters=None, target=Some(response)"));
}

#[test]
fn reflection_corpus_drives_generated_runtime_wire_regressions() {
    let corpus: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            workspace_root()
                .unwrap()
                .join("test-data/schema-conformance/model-v1.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let case = |id: &str| {
        corpus["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|case| case["id"] == id)
            .unwrap()
    };
    let binary_expected = case("canonical/binary-mime")["expected"].to_string();
    let config_expected = case("config/canonical-entry")["expected"].to_string();
    let request_expected = format!(
        "{{\"parameters\":{{\"kind\":\"tuple\",\"value\":{{\"elements\":[]}}}},\"config\":[{config_expected},{{\"path\":[\"optional\"],\"value\":\"west\"}}],\"env\":{{\"REGION\":\"west\"}},\"keyed\":true}}"
    );

    let mut agent_type = agent(
        "ConfigAgent",
        "moonbit",
        vec![],
        vec![method("ping", vec![], None)],
        vec![],
        AgentMode::Durable,
    );
    agent_type.config = vec![local_config(vec!["limits", "maximum"], SchemaType::s64())];
    let pkg = GeneratedPackage::new(agent_type);
    let source = r#"test "reflection corpus bridge wire cases" {
  let mime_type = "application/octet-stream"
  let binary_value = BinaryValue(b"\xfb\xff", Some(mime_type))
  assert_eq(
    schema_value_to_json(binary_value).stringify(),
    "{\"kind\":\"binary\",\"value\":{\"bytes\":[251,255],\"mimeType\":\"application/octet-stream\"}}",
  )
  let binary_codec = public_value_codec(
    "{\"root\":{\"kind\":\"binary\",\"value\":{\"restrictions\":{}}}}",
  )
  assert_eq(
    binary_codec.encode_application(binary_value).stringify(),
    __BINARY_EXPECTED__,
  )
  let s64_codec = public_value_codec(
    "{\"root\":{\"kind\":\"s64\",\"value\":{}}}",
  )
  let entry = AgentConfigEntry::{
    path: ["limits", "maximum"],
    value: s64_codec.encode_application(S64Value(9223372036854775807L)),
  }
  let option_codec = public_value_codec(
    "{\"root\":{\"kind\":\"option\",\"value\":{\"inner\":{\"kind\":\"string\",\"value\":{}}}}}",
  )
  let option_value = OptionValue(Some(StringValue("west")))
  assert_eq(
    option_codec.encode(option_value).stringify(),
    "{\"kind\":\"option\",\"value\":{\"inner\":{\"kind\":\"string\",\"value\":\"west\"}}}",
  )
  assert_eq(option_codec.encode_application(option_value).stringify(), "\"west\"")
  let variant_codec = public_value_codec(
    "{\"root\":{\"kind\":\"variant\",\"value\":{\"cases\":[{\"name\":\"payload\",\"payload\":{\"kind\":\"string\",\"value\":{}}}]}}}",
  )
  assert_eq(
    variant_codec
    .encode_application(VariantValue(0, Some(StringValue("value"))))
    .stringify(),
    "{\"payload\":\"value\"}",
  )
  let result_codec = public_value_codec(
    "{\"root\":{\"kind\":\"result\",\"value\":{\"spec\":{\"ok\":{\"kind\":\"string\",\"value\":{}}}}}}",
  )
  assert_eq(
    result_codec
    .encode_application(ResultValue(ResultOk(Some(StringValue("ready")))))
    .stringify(),
    "{\"ok\":\"ready\"}",
  )
  let union_codec = public_value_codec(
    "{\"root\":{\"kind\":\"union\",\"value\":{\"spec\":{\"branches\":[{\"tag\":\"command\",\"body\":{\"kind\":\"string\",\"value\":{}},\"discriminator\":{\"rule\":\"prefix\",\"value\":{\"prefix\":\"cmd:\"}}}]}}}}",
  )
  assert_eq(
    union_codec
    .encode_application(UnionValue("command", StringValue("cmd:run")))
    .stringify(),
    "\"cmd:run\"",
  )
  let option_entry = AgentConfigEntry::{
    path: ["optional"],
    value: option_codec.encode_application(option_value),
  }
  let request = render_create_agent_request(
    TupleValue([]),
    [entry, option_entry],
    [("REGION", "west")],
    true,
  )
  assert_eq(request, __REQUEST_EXPECTED__)
}
"#
    .replace(
        "__BINARY_EXPECTED__",
        &serde_json::to_string(&binary_expected).unwrap(),
    )
    .replace(
        "__REQUEST_EXPECTED__",
        &serde_json::to_string(&request_expected).unwrap(),
    );
    std::fs::write(
        pkg.module_dir().join("runtime/reflection_wire_wbtest.mbt"),
        source,
    )
    .unwrap();
    pkg.test_native();
}

/// An ephemeral agent gets only `upsert`, so its local config declarations
/// produce no override parameters.
#[test]
fn ephemeral_config_agent_offers_only_upsert() {
    let mut agent_type = agent(
        "EphemeralConfigAgent",
        "moonbit",
        vec![],
        vec![method("ping", vec![], None)],
        vec![],
        AgentMode::Ephemeral,
    );
    agent_type.config = vec![AgentConfigDeclarationSchema {
        source: AgentConfigSource::Local,
        default_value: None,
        path: vec!["region".to_string()],
        value_type: SchemaType::string(),
    }];
    let pkg = GeneratedPackage::new(agent_type);
    let client = pkg.client_source();

    assert!(
        client.contains("pub fn EphemeralConfigAgent::upsert() -> EphemeralConfigAgent raise {")
    );
    assert!(!client.contains("EphemeralConfigAgent::create("));
    assert!(!client.contains("config_region"));
    assert!(!client.contains("@runtime.create_agent("));
}

/// A constructor parameter whose normalized name collides with a generated
/// `config_<path>` override parameter must still produce a module that compiles.
#[test]
fn config_param_names_are_deconflicted() {
    let mut agent_type = agent(
        "ConfigCollisionAgent",
        "moonbit",
        // Normalizes to `config_api_key`, colliding with the override param below.
        vec![field("config-api-key", SchemaType::string())],
        vec![method("ping", vec![], None)],
        vec![],
        AgentMode::Durable,
    );
    agent_type.config = vec![AgentConfigDeclarationSchema {
        source: AgentConfigSource::Local,
        default_value: None,
        path: vec!["api-key".to_string()],
        value_type: SchemaType::string(),
    }];
    // Constructing the package type-checks the generated module with `moon check`.
    let pkg = GeneratedPackage::new(agent_type);
    let client = pkg.client_source();
    // The override param is bumped away from the constructor param.
    assert!(client.contains("config_api_key_2? : String"));
}

// --- Multimodal input / output ---------------------------------------------

#[test]
fn constructor_multimodal_is_precomputed() {
    let agent_type = agent(
        "VisionSession",
        "moonbit",
        vec![field(
            "input",
            multimodal(vec![
                ("text", SchemaType::string()),
                (
                    "image",
                    unstructured_binary_schema_type(BinaryRestrictions::default()),
                ),
            ]),
        )],
        vec![],
        vec![],
        AgentMode::Durable,
    );
    let pkg = GeneratedPackage::new(agent_type);
    let client = pkg.client_source();

    assert!(client.contains("pub(all) enum Multimodal0 {"));
    assert!(client.contains(
        "pub fn VisionSession::upsert(input : Array[Multimodal0]) -> VisionSession raise {"
    ));
    assert!(client.contains("let f0 = encode_Multimodal0(input)"));
}

#[test]
fn multimodal_input_and_output_are_generated() {
    let cases = || {
        vec![
            ("text", SchemaType::string()),
            (
                "image",
                unstructured_binary_schema_type(BinaryRestrictions::default()),
            ),
        ]
    };
    let agent_type = agent(
        "VisionAgent",
        "moonbit",
        vec![],
        vec![method(
            "analyze",
            vec![field("input", multimodal(cases()))],
            Some(multimodal(cases())),
        )],
        vec![],
        AgentMode::Durable,
    );
    let pkg = GeneratedPackage::new(agent_type);
    let client = pkg.client_source();

    // One enum per distinct case list, with a case per modality.
    assert!(client.contains("pub(all) enum Multimodal0 {"));
    assert!(client.contains("Text(String)"));
    assert!(client.contains("Image(@runtime.UnstructuredBinary)"));
    // Codecs.
    assert!(client.contains(
        "pub fn encode_Multimodal0(values : Array[Multimodal0]) -> @runtime.SchemaValue {"
    ));
    assert!(client.contains(
        "pub fn decode_Multimodal0(value : @runtime.SchemaValue) -> Array[Multimodal0] raise {"
    ));
    // Method input is the multimodal array; output is the multimodal array too.
    assert!(client.contains(
        "pub async fn VisionAgent::analyze(self : VisionAgent, input : Array[Multimodal0]) -> Array[Multimodal0] raise {"
    ));
    // Multimodal input is still packed as a one-field record on the wire.
    assert!(client.contains("let f0 = encode_Multimodal0(input)"));
    assert!(client.contains("let parameters = @runtime.RecordValue([f0])"));
    // Output decodes the bare list value.
    assert!(client.contains("decode_Multimodal0(value)"));
    // The shared case list reuses a single enum.
    assert!(!client.contains("Multimodal1"));
}

/// Two methods sharing the same modality case list reuse a single multimodal
/// enum; a different case list gets its own.
#[test]
fn multimodal_enums_are_deduplicated() {
    let text_image = || {
        vec![
            ("text", SchemaType::string()),
            (
                "image",
                unstructured_binary_schema_type(BinaryRestrictions::default()),
            ),
        ]
    };
    let agent_type = agent(
        "MultiAgent",
        "moonbit",
        vec![],
        vec![
            method(
                "a",
                vec![field("in", multimodal(text_image()))],
                Some(multimodal(text_image())),
            ),
            method("b", vec![field("in", multimodal(text_image()))], None),
            method(
                "c",
                vec![field(
                    "in",
                    multimodal(vec![("note", SchemaType::string())]),
                )],
                None,
            ),
        ],
        vec![],
        AgentMode::Durable,
    );
    let pkg = GeneratedPackage::new(agent_type);
    let client = pkg.client_source();

    assert!(client.contains("pub(all) enum Multimodal0 {"));
    assert!(client.contains("pub(all) enum Multimodal1 {"));
    assert!(!client.contains("pub(all) enum Multimodal2 {"));
}

// --- Unstructured text / binary restrictions -------------------------------

#[test]
fn unstructured_text_and_binary_decoders_leave_restrictions_to_the_server() {
    let agent_type = agent(
        "MediaAgent",
        "moonbit",
        vec![],
        vec![
            method(
                "get_caption",
                vec![],
                Some(unstructured_text_schema_type(TextRestrictions {
                    languages: Some(vec!["en".to_string(), "de".to_string()]),
                    ..Default::default()
                })),
            ),
            method(
                "get_image",
                vec![],
                Some(unstructured_binary_schema_type(BinaryRestrictions {
                    mime_types: Some(vec!["image/png".to_string()]),
                    ..Default::default()
                })),
            ),
        ],
        vec![],
        AgentMode::Durable,
    );
    let pkg = GeneratedPackage::new(agent_type);
    let client = pkg.client_source();

    // Ergonomic wrapper return types.
    assert!(client.contains("-> @runtime.UnstructuredText raise {"));
    assert!(client.contains("-> @runtime.UnstructuredBinary raise {"));
    // Decode leaves the allowed language / MIME lists to the server.
    assert!(client.contains("@runtime.unstructured_text_from_schema_value(\"output\", value)"));
    assert!(client.contains("@runtime.unstructured_binary_from_schema_value(\"output\", value)"));
}

#[test]
fn external_recursive_stream_client_compiles() {
    let recursive = TypeId::new("streaming.Node");
    let mut agent_type = agent(
        "StreamingAgent",
        "rust",
        vec![],
        vec![method(
            "exchange",
            vec![field(
                "roots",
                SchemaType::list(SchemaType::ref_to(recursive.clone())),
            )],
            Some(SchemaType::option(SchemaType::stream(Some(
                SchemaType::binary(BinaryRestrictions::default()),
            )))),
        )],
        vec![def(
            "streaming.Node",
            SchemaType::record(vec![
                named_field("name", SchemaType::string()),
                named_field(
                    "children",
                    SchemaType::list(SchemaType::ref_to(TypeId::new("streaming.Node"))),
                ),
                named_field(
                    "events",
                    SchemaType::stream(Some(SchemaType::stream(Some(SchemaType::u8())))),
                ),
            ]),
        )],
        AgentMode::Durable,
    );
    agent_type.source_language = "rust".to_string();
    let pkg = GeneratedPackage::new(agent_type);
    let client = pkg.client_source();
    assert!(client.contains("@runtime.invoke_streaming_agent"));
    assert!(client.contains("wire_kind=\"u8\""));
    assert!(!client.contains("trigger_exchange"));
    assert!(!client.contains("schedule_exchange"));
    let runtime_manifest =
        std::fs::read_to_string(pkg.module_dir().join("runtime/moon.pkg")).unwrap();
    assert!(runtime_manifest.contains("\"streaming-agent-client/runtime/ws_adapter\" @websocket"));
    assert!(!runtime_manifest.contains("__GOLEM_MODULE__"));
    assert!(
        pkg.module_dir()
            .join("runtime/ws_adapter/client.mbt")
            .exists()
    );
    std::fs::copy(
        workspace_root()
            .unwrap()
            .join("golem-client/tests/fixtures/stream-session-v1/binary-messages.json"),
        pkg.module_dir().join("binary-messages.json"),
    )
    .unwrap();
    for fixture in ["json-messages.json", "malformed.json", "schema-values.json"] {
        std::fs::copy(
            workspace_root()
                .unwrap()
                .join("golem-client/tests/fixtures/stream-session-v1")
                .join(fixture),
            pkg.module_dir().join(fixture),
        )
        .unwrap();
    }
    let mod_path = pkg.module_dir().join("moon.mod");
    let module = std::fs::read_to_string(&mod_path).unwrap();
    std::fs::write(
        &mod_path,
        module.replacen("import {", "import {\n  \"moonbitlang/x@0.5.1\",", 1),
    )
    .unwrap();
    let manifest_path = pkg.module_dir().join("runtime/moon.pkg");
    let mut manifest = std::fs::read_to_string(&manifest_path).unwrap();
    manifest = manifest.replacen(
        "import {",
        "import {\n  \"moonbitlang/core/encoding/base64\",\n  \"moonbitlang/x/fs\" @fs,",
        1,
    );
    std::fs::write(&manifest_path, manifest).unwrap();
    std::fs::write(
        pkg.module_dir().join("runtime/frozen_fixture_wbtest.mbt"),
        r#"///|
fn fixture_type(input : Json) -> Json raise {
  let object = expect_object(input)
  let kind = expect_string(get_field(object, "kind"))
  let value = match kind {
    "ref" => pvc_obj([("id", get_field(object, "name"))])
    "text" => pvc_obj([("restrictions", pvc_obj([]))])
    "binary" => {
      let restrictions : Array[(String, Json)] = []
      for name in ["mimeTypes", "minBytes", "maxBytes"] {
        match object.get(name) {
          Some(value) => restrictions.push((name, value))
          None => ()
        }
      }
      pvc_obj([("restrictions", pvc_obj(restrictions))])
    }
    "path" => pvc_obj([("spec", pvc_obj([]))])
    "url" => pvc_obj([("restrictions", pvc_obj([]))])
    "quantity" => pvc_obj([
      ("spec", pvc_obj([
        ("baseUnit", Json::string("kg")),
        ("allowedSuffixes", Json::array([])),
      ])),
    ])
    "record" => pvc_obj([
      ("fields", Json::array(expect_array(get_field(object, "fields")).map(field => {
        let field = expect_object(field)
        pvc_obj([
          ("name", get_field(field, "name")),
          ("body", fixture_type(get_field(field, "type"))),
        ])
      }))),
    ])
    "tuple" => pvc_obj([
      ("elements", Json::array(expect_array(get_field(object, "elements")).map(fixture_type))),
    ])
    "list" => pvc_obj([("element", fixture_type(get_field(object, "element")))])
    "fixed-list" => pvc_obj([
      ("element", fixture_type(get_field(object, "element"))),
      ("length", get_field(object, "length")),
    ])
    "map" => pvc_obj([
      ("key", fixture_type(get_field(object, "key"))),
      ("value", fixture_type(get_field(object, "value"))),
    ])
    "enum" => pvc_obj([("cases", get_field(object, "cases"))])
    "flags" => pvc_obj([("flags", get_field(object, "flags"))])
    "variant" => pvc_obj([
      ("cases", Json::array(expect_array(get_field(object, "cases")).map(case => {
        let case = expect_object(case)
        let fields = [("name", get_field(case, "name"))]
        match case.get("type") {
          Some(value) => fields.push(("payload", fixture_type(value)))
          None => ()
        }
        pvc_obj(fields)
      }))),
    ])
    "option" => pvc_obj([("inner", fixture_type(get_field(object, "inner")))])
    "result" => {
      let spec : Array[(String, Json)] = []
      for name in ["ok", "err"] {
        match object.get(name) {
          Some(Json::Null) | None => ()
          Some(value) => spec.push((name, fixture_type(value)))
        }
      }
      pvc_obj([("spec", pvc_obj(spec))])
    }
    "union" => pvc_obj([
      ("spec", pvc_obj([
        ("branches", Json::array(expect_array(get_field(object, "branches")).map(branch => {
          let branch = expect_object(branch)
          let discriminator = expect_object(get_field(branch, "discriminator"))
          pvc_obj([
            ("tag", get_field(branch, "name")),
            ("body", fixture_type(get_field(branch, "type"))),
            ("discriminator", pvc_obj([
              ("rule", Json::string("prefix")),
              ("value", pvc_obj([("prefix", get_field(discriminator, "prefix"))])),
            ])),
          ])
        }))),
      ])),
    ])
    "stream" => {
      let fields : Array[(String, Json)] = []
      match object.get("inner") {
        Some(Json::Null) | None => ()
        Some(value) => fields.push(("inner", fixture_type(value)))
      }
      pvc_obj(fields)
    }
    _ => pvc_obj([])
  }
  pvc_obj([("kind", Json::string(kind)), ("value", value)])
}

///|
fn fixture_graph(vector : Map[String, Json]) -> Json raise {
  let defs : Array[Json] = []
  match vector.get("definitions") {
    Some(Json::Object(values)) =>
      for id, body in values {
        defs.push(pvc_obj([
          ("id", Json::string(id)),
          ("name", Json::string(id)),
          ("body", fixture_type(body)),
        ]))
      }
    _ => ()
  }
  pvc_obj([
    ("defs", Json::array(defs)),
    ("root", fixture_type(get_field(vector, "schema"))),
  ])
}

///|
test "binary codec matches every frozen public v1 frame" {
  let fixture = expect_object(parse_strict_json(@fs.read_file_to_string("binary-messages.json")))
  let vectors = expect_array(get_field(fixture, "vectors"))
  for vector in vectors {
    let object = expect_object(vector)
    ignore(expect_string(get_field(object, "name")))
    let metadata = parse_strict_json(expect_string(get_field(object, "metadata")))
    let payload_hex = expect_string(get_field(object, "payloadHex"))
    let payload = Bytes::makei(payload_hex.length() / 2, i => {
      let pair = payload_hex[i * 2:i * 2 + 2]
      @string.parse_int(pair, base=16).to_byte()
    })
    let actual = @base64.encode(encode_binary_envelope(metadata, payload), padding=true)
    assert_true(actual == expect_string(get_field(object, "frameBase64")))
  }
}

///|
test "native value codec directly consumes the frozen schema-value fixtures" {
  let fixture = expect_object(parse_strict_json(@fs.read_file_to_string("schema-values.json")))
  for vector in expect_array(get_field(fixture, "vectors")) {
    let vector = expect_object(vector)
    let canonical = expect_string(get_field(vector, "canonical"))
    let codec = public_value_codec(fixture_graph(vector).stringify())
    let encoded = codec.encode(codec.decode(parse_strict_json(canonical))).stringify()
    assert_eq(encoded, canonical)
  }
}

///|
test "native value codec directly rejects the frozen malformed schema-value fixtures" {
  let fixture = expect_object(parse_strict_json(@fs.read_file_to_string("malformed.json")))
  for vector in expect_array(get_field(fixture, "vectors")) {
    let vector = expect_object(vector)
    if expect_string(get_field(vector, "lane")) == "schema-value" {
      let codec = public_value_codec(fixture_graph(vector).stringify())
      assert_true(raises(() => {
        ignore(codec.decode(parse_strict_json(expect_string(get_field(vector, "input")))))
      }))
    }
  }
}

///|
test "text codec directly consumes frozen canonical and malformed fixtures" {
  let messages = expect_object(parse_strict_json(@fs.read_file_to_string("json-messages.json")))
  for vector in expect_array(get_field(messages, "vectors")) {
    let vector = expect_object(vector)
    let canonical = expect_string(get_field(vector, "canonical"))
    assert_eq(parse_strict_json(canonical).stringify(), canonical)
    if expect_string(get_field(vector, "direction")) == "server" {
      let message = expect_object(parse_strict_json(canonical))
      let kind = expect_string(get_field(vector, "type"))
      validate_message_fields(message, kind)
      if kind == "stream-end" {
        ignore(validate_server_stream_end(message))
      }
      if kind == "invocationFinished" {
        let outcome = expect_object(get_field(message, "outcome"))
        if expect_string(get_field(outcome, "kind")) == "failure" {
          ignore(failure_outcome(outcome))
        }
      }
    }
  }
  let malformed = expect_object(parse_strict_json(@fs.read_file_to_string("malformed.json")))
  for vector in expect_array(get_field(malformed, "vectors")) {
    let object = expect_object(vector)
    if expect_string(get_field(object, "name")) == "invalid-json" {
      assert_true(raises(() => {
        ignore(parse_strict_json(expect_string(get_field(object, "input"))))
      }))
    }
  }
}

///|
fn fixture_message(name : String) -> Map[String, Json] raise {
  let messages = expect_object(parse_strict_json(@fs.read_file_to_string("json-messages.json")))
  for vector in expect_array(get_field(messages, "vectors")) {
    let vector = expect_object(vector)
    if expect_string(get_field(vector, "name")) == name {
      return expect_object(parse_strict_json(expect_string(get_field(vector, "canonical"))))
    }
  }
  fail("missing vector \{name}")
}

///|
test "agent failures surface stderr and still reject unknown members" {
  let rejection = fixture_message("invocation-rejected-previous-invocation-failed")
  validate_message_fields(rejection, "invocationRejected")
  assert_eq(
    reported_failure(rejection),
    InvocationFailed(
      code="previous-invocation-failed",
      message="intentional invocation failure",
      stderr=Some("intentional failure stderr\n"),
    ),
  )
  let finished = fixture_message("invocation-finished-failure-with-stderr")
  validate_message_fields(finished, "invocationFinished")
  let outcome = expect_object(get_field(finished, "outcome"))
  assert_eq(
    failure_outcome(outcome),
    InvocationFailed(
      code="invocation-failed",
      message="intentional invocation failure",
      stderr=Some("intentional failure stderr\n"),
    ),
  )
  let without_stderr = expect_object(get_field(fixture_message("invocation-finished-failure"), "outcome"))
  assert_true(failure_outcome(without_stderr) is InvocationFailed(stderr=None, ..))
  rejection["extra"] = Json::string("x")
  assert_true(raises(() => validate_message_fields(rejection, "invocationRejected")))
  outcome["extra"] = Json::string("x")
  assert_true(raises(() => ignore(failure_outcome(outcome))))
  finished["stderr"] = Json::string("misplaced")
  assert_true(raises(() => validate_message_fields(finished, "invocationFinished")))
}
"#,
    )
    .unwrap();
    pkg.test_native();
}

#[test]
#[test_r::timeout("300s")]
async fn accepted_streaming_invocation_recovers_with_takeover() {
    let pkg = GeneratedPackage::new(agent(
        "RecoveryAgent",
        "rust",
        vec![],
        vec![method(
            "run",
            vec![],
            Some(SchemaType::stream(Some(SchemaType::u8()))),
        )],
        vec![],
        AgentMode::Durable,
    ));
    let window = "Within(10000)";
    const STABLE: &str = "5000";
    for (mode, expected_error, reconnect, stable) in [
        ("output-mapping-replay", "", window, STABLE),
        (
            "mapping-channel-rebound",
            "stream-conflict: stream channel rebound",
            window,
            STABLE,
        ),
        (
            "mapping-token-rebound",
            "stream-conflict: stream token received two channels",
            window,
            STABLE,
        ),
        (
            "mapping-direction-rebound",
            "stream-conflict: stream channel rebound",
            window,
            STABLE,
        ),
        (
            "mapping-duplicate",
            "invalid-channel: duplicate channel mapping",
            window,
            STABLE,
        ),
        (
            "input-registration-rebound",
            "stream-conflict: input stream token rebound",
            window,
            STABLE,
        ),
        ("success", "", window, STABLE),
        ("success-id", "", window, STABLE),
        ("success-key-known", "", window, STABLE),
        ("resume-retryable", "", window, STABLE),
        ("initial", "terminal rejection", window, STABLE),
        ("other", "terminal rejection", window, STABLE),
        (
            "mismatch",
            "attempt-conflict: rejection attempt does not match",
            window,
            STABLE,
        ),
        ("second", "terminal rejection", window, STABLE),
        ("second-retryable", "terminal rejection", window, STABLE),
        (
            "takeover-mismatch",
            "attempt-conflict: rejection attempt does not match",
            window,
            STABLE,
        ),
        ("start-closed", "unreachable", "Within(500)", STABLE),
        ("start-blackhole", "unreachable", "Within(1500)", STABLE),
        ("start-unanswered", "unreachable", "Within(500)", STABLE),
        ("start-unread", "unreachable", "Within(1000)", STABLE),
        ("start-503", "", window, STABLE),
        ("start-no-limit", "", "Unlimited", STABLE),
        ("start-retryable", "", window, STABLE),
        ("window-reset", "", "Within(1000)", "1000"),
        ("resume-unreachable", "unreachable", "Within(500)", STABLE),
        ("resume-routing-miss", "", window, STABLE),
        ("accept-drop", "unreachable", "Within(800)", "400"),
        ("stable-reset", "", "Within(1000)", "300"),
        ("input-failure-replay", "", window, STABLE),
        ("input-eof-replay", "", window, STABLE),
        ("input-server-failure", "", window, STABLE),
        ("input-server-outcome-resume", "", window, STABLE),
        ("input-queued-ready", "", window, STABLE),
        ("queued-ready", "", window, STABLE),
        (
            "ready-twice",
            "protocol-error: unexpected invocation readiness",
            window,
            STABLE,
        ),
        (
            "ready-mismatch",
            "attempt-conflict: acceptance attempt does not match",
            window,
            STABLE,
        ),
        ("output-failed", "typed-failure", window, STABLE),
        ("output-cancel-race", "", window, STABLE),
        ("output-cancel-after-resume-head", "", window, STABLE),
        ("output-cancel-partial-packed", "", window, STABLE),
        ("terminal-accounting", "", window, STABLE),
        ("output-admission-cancel", "", window, STABLE),
        ("input-prefetch-delayed", "", window, STABLE),
        ("input-prefetch-before-attachment", "", window, STABLE),
        (
            "output-consumer-cancelled",
            "consumer-cancelled",
            window,
            STABLE,
        ),
    ] {
        eprintln!("MoonBit recovery mode: {mode}");
        let server = recovery::RecoveryServer::start(mode);
        std::fs::write(
            pkg.module_dir().join("runtime/recovery_wbtest.mbt"),
            include_str!("moonbit_recovery.mbt")
                .replace(
                    "parameters=Some(TupleValue([])),\n    target=None,",
                    if mode == "success-id" {
                        "parameters=None,\n    target=Some({ agent_id: try! AgentId::parse(\"00000000-0000-8000-8000-000000000abc\"), agent_fingerprint: \"pinned\" }),"
                    } else {
                        "parameters=Some(TupleValue([])),\n    target=None,"
                    },
                )
                .replace(
                    "let resolved = recovery_agent()",
                    if mode == "success-key-known" {
                        "let resolved = recovery_agent()\n  resolved.known_agent_id = Some(AgentId::parse(\"00000000-0000-8000-8000-000000000abc\"))"
                    } else {
                        "let resolved = recovery_agent()"
                    },
                )
                .replace("__PORT__", &server.port.to_string())
                .replace("__MODE__", mode)
                .replace("__ERROR__", expected_error)
                .replace("__RECONNECT__", reconnect)
                .replace("__STABLE__", stable)
                // Large enough to fill the socket buffers of a peer that stops reading.
                .replace(
                    "__START_TEXT_BYTES__",
                    if mode == "start-unread" {
                        "8388608"
                    } else {
                        "0"
                    },
                ),
        )
        .unwrap();
        // The runtime's own tests run with the other generated modules; each
        // mode runs only its recovery test against its peer.
        pkg.test_native_paths(&["runtime/recovery_wbtest.mbt"]);
        server.finish();
    }
}

// Input ownership moves into an invocation, so a stream already consumed
// directly must not subsequently be registered as an input.
#[test]
fn consumed_stream_cannot_be_registered_as_invocation_input() {
    let pkg = GeneratedPackage::new(agent(
        "AffineStreamAgent",
        "rust",
        vec![],
        vec![method(
            "consume",
            vec![field("input", SchemaType::stream(Some(SchemaType::u8())))],
            None,
        )],
        vec![],
        AgentMode::Durable,
    ));
    std::fs::write(
        pkg.module_dir().join("runtime/consumed_input_wbtest.mbt"),
        r#"///|
async test "consumed stream cannot move into an invocation" {
  let stream = AgentStream::from_next(async fn() { None })
  ignore(stream.next())
  let context = StreamEncodeContext::new()
  inspect(
    (try Some(register_input_stream(
      context,
      stream,
      async fn(value) { U8Value(value) },
      u8_public_codec(),
    )) catch { _ => None }) is None,
    content="true",
  )
}
"#,
    )
    .unwrap();
    pkg.test_native();
}

// Input ownership moves into an invocation, so application code must not
// retain cancellation or drop authority after registration.
#[test]
fn invocation_owned_stream_rejects_application_cancel_and_drop() {
    let pkg = GeneratedPackage::new(agent(
        "MovedStreamAgent",
        "rust",
        vec![],
        vec![method(
            "consume",
            vec![field("input", SchemaType::stream(Some(SchemaType::u8())))],
            None,
        )],
        vec![],
        AgentMode::Durable,
    ));
    std::fs::write(
        pkg.module_dir()
            .join("runtime/moved_input_cancel_wbtest.mbt"),
        r#"///|
async test "invocation-owned stream rejects application cancellation" {
  let mut cancellations = 0
  let cancel_stream = AgentStream::from_next(
    async fn() { None },
    on_cancel=async fn(_) { cancellations += 1 },
  )
  let drop_stream = AgentStream::from_next(
    async fn() { None },
    on_cancel=async fn(_) { cancellations += 1 },
  )
  let context = StreamEncodeContext::new()
  ignore(register_input_stream(
    context,
    cancel_stream,
    async fn(value) { U8Value(value) },
    u8_public_codec(),
  ))
  ignore(register_input_stream(
    context,
    drop_stream,
    async fn(value) { U8Value(value) },
    u8_public_codec(),
  ))
  let cancel_rejected = (try Some(cancel_stream.cancel()) catch { _ => None }) is None
  let drop_rejected = (try Some(drop_stream.drop()) catch { _ => None }) is None
  debug_inspect([cancel_rejected, drop_rejected], content="[true, true]")
  inspect(cancellations, content="0")
}
"#,
    )
    .unwrap();
    pkg.test_native();
}

fn kilograms() -> SchemaType {
    SchemaType::quantity(QuantitySpec {
        base_unit: "kg".into(),
        allowed_suffixes: vec!["g".into(), "kg".into()],
        min: None,
        max: None,
    })
}

fn meters() -> SchemaType {
    SchemaType::quantity(QuantitySpec {
        base_unit: "m".into(),
        allowed_suffixes: vec![],
        min: None,
        max: None,
    })
}

fn captions() -> SchemaType {
    SchemaType::text(TextRestrictions {
        languages: Some(vec!["en".into(), "de".into()]),
        ..Default::default()
    })
}

fn rich_def() -> SchemaTypeDef {
    def(
        "rich",
        SchemaType::record(vec![
            named_field("weight", kilograms()),
            named_field("distance", meters()),
            named_field("caption", captions()),
            named_field("note", SchemaType::text(TextRestrictions::default())),
            named_field("payload", SchemaType::binary(BinaryRestrictions::default())),
            named_field("weights", SchemaType::list(SchemaType::option(kilograms()))),
            named_field(
                "image",
                SchemaType::binary(BinaryRestrictions {
                    mime_types: Some(vec!["image/png".into()]),
                    ..Default::default()
                }),
            ),
        ]),
    )
}

/// An agent using the rich `quantity`, bare `text` and bare `binary` kinds.
fn rich_agent() -> AgentTypeSchema {
    agent(
        "RichAgent",
        "moonbit",
        vec![field("unit", kilograms())],
        vec![
            method(
                "measure",
                vec![field("input", ref_to("rich"))],
                Some(ref_to("rich")),
            ),
            method(
                "label",
                vec![field("text", SchemaType::text(TextRestrictions::default()))],
                Some(captions()),
            ),
            method("weigh", vec![], Some(kilograms())),
            method(
                "blob",
                vec![field(
                    "data",
                    SchemaType::binary(BinaryRestrictions::default()),
                )],
                Some(SchemaType::binary(BinaryRestrictions::default())),
            ),
        ],
        vec![rich_def()],
        AgentMode::Durable,
    )
}

#[test]
fn external_rich_kinds_round_trip_check_units_and_leave_languages_to_the_server() {
    let pkg = GeneratedPackage::new(rich_agent());
    let client = pkg.client_source();
    for expected in [
        "#derive(Debug, Eq)\npub(all) struct UnitKg {}",
        "pub impl @runtime.QuantityUnit for UnitKg with fn allowed_suffixes() {",
        "#derive(Debug, Eq)\npub(all) struct UnitM {}",
        "pub impl @runtime.TextSpec for TextSpec1 with fn languages() {",
        "weight : @runtime.Quantity[UnitKg]",
        "distance : @runtime.Quantity[UnitM]",
        "caption : @runtime.Text[TextSpec1]",
        "note : @runtime.Text[TextSpec0]",
        "payload : @runtime.AgentBinary",
        "weights : Array[@runtime.Quantity[UnitKg]?]",
        "-> @runtime.Quantity[UnitKg] raise {",
        "-> @runtime.Text[TextSpec1] raise {",
    ] {
        assert!(client.contains(expected), "missing {expected}:\n{client}");
    }
    let graph = SchemaGraph {
        defs: vec![rich_def()],
        root: ref_to("rich"),
    };
    let graph_json = serde_json::to_string(&serde_json::to_string(&graph).unwrap()).unwrap();
    std::fs::write(
        pkg.module_dir().join("client/rich_wbtest.mbt"),
        r#"///|
fn client_rejects(f : () -> Unit raise) -> Bool {
  try f() catch {
    _ => true
  } noraise {
    _ => false
  }
}

///|
fn rich_codec() -> @runtime.PublicValueCodec raise {
  @runtime.public_value_codec(__GRAPH__)
}

///|
fn sample() -> Rich raise {
  {
    weight: @runtime.Quantity::new(1500L, 3, "kg"),
    distance: @runtime.Quantity::new(42L, 0, "m"),
    caption: @runtime.Text::new("hello", language="en"),
    note: @runtime.Text::new("plain"),
    payload: { bytes: b"\x00\xff", mime_type: None },
    weights: [Some(@runtime.Quantity::new(5L, 0, "g")), None],
    image: { bytes: b"\x89", mime_type: Some("image/png") },
  }
}

///|
fn sample_value(weight_unit : String, language : String) -> @runtime.SchemaValue {
  @runtime.RecordValue([
    @runtime.QuantityValue(1L, 0, weight_unit),
    @runtime.QuantityValue(1L, 0, "m"),
    @runtime.TextValue("hello", Some(language)),
    @runtime.TextValue("plain", None),
    @runtime.BinaryValue(b"", None),
    @runtime.ListValue([]),
    @runtime.BinaryValue(b"", None),
  ])
}

///|
test "rich kinds round trip through the public codec" {
  let codec = rich_codec()
  let value = sample()
  let json = codec.encode(encode_Rich(value))
  assert_eq(decode_Rich(codec.decode(json)), value)
}

///|
test "quantity constructor rejects a unit outside the schema" {
  assert_true(
    client_rejects(() => {
      let _ : @runtime.Quantity[UnitKg] = @runtime.Quantity::new(1L, 0, "lb")
    }),
  )
  assert_true(
    client_rejects(() => {
      let _ : @runtime.Quantity[UnitM] = @runtime.Quantity::new(1L, 0, "km")
    }),
  )
}

///|
test "quantity unit outside the schema is rejected on encode and decode" {
  let codec = rich_codec()
  ignore(codec.encode(sample_value("g", "en")))
  assert_true(client_rejects(() => ignore(codec.encode(sample_value("lb", "en")))))
  let foreign = @runtime.schema_value_to_json(sample_value("lb", "en"))
  assert_true(client_rejects(() => ignore(codec.decode(foreign))))
  assert_true(client_rejects(() => ignore(decode_Rich(sample_value("lb", "en")))))
}

///|
test "text language outside the schema is left to the server" {
  let codec = rich_codec()
  let foreign = sample_value("kg", "fr")
  assert_true(codec.decode(codec.encode(foreign)) == foreign)
}
"#
        .replace("__GRAPH__", &graph_json),
    )
    .unwrap();
    pkg.test_native();
}

#[test]
fn guest_rich_kinds_use_sdk_types_check_units_and_leave_restrictions_to_the_server() {
    let guest = generate_without_check(rich_agent(), MoonBitBridgeMode::GuestWasmRpc);
    let client = std::fs::read_to_string(guest.path().join("client/client.mbt")).unwrap();
    for expected in [
        "pub impl @schema.QuantityUnit for UnitKg with fn base_unit() {",
        "pub impl @schema.TextSpec for TextSpec1 with fn languages() {",
        "weight : @schema.Quantity[UnitKg]",
        "caption : @schema.Text[TextSpec1]",
        "note : @schema.Text[TextSpec0]",
        "payload : @schema.AgentBinary",
        "image : @schema.AgentBinary",
        "-> @schema.Quantity[UnitKg] {",
        "-> @schema.AgentBinary {",
    ] {
        assert!(client.contains(expected), "missing {expected}:\n{client}");
    }
    std::fs::write(
        guest.path().join("client/rich_wbtest.mbt"),
        r#"///|
fn sample(language : String, image_mime? : String = "image/png") -> Rich raise {
  {
    weight: @schema.Quantity::new(1500L, 3, "kg"),
    distance: @schema.Quantity::new(42L, 0, "m"),
    caption: @schema.Text::new("hello", language~),
    note: @schema.Text::new("plain"),
    payload: { bytes: b"\x00\xff", mime_type: Some("application/octet-stream") },
    weights: [Some(@schema.Quantity::new(5L, 0, "g")), None],
    image: { bytes: b"\x89", mime_type: Some(image_mime) },
  }
}

///|
fn sample_value(
  weight_unit : String,
  language : String,
  image_mime? : String? = None,
) -> @model.SchemaValue {
  Record([
    Quantity({ mantissa: 1L, scale: 0, unit: weight_unit }),
    Quantity({ mantissa: 1L, scale: 0, unit: "m" }),
    Text("hello", Some(language)),
    Text("plain", None),
    Binary([], None),
    List([]),
    Binary([], image_mime),
  ])
}

///|
fn assert_decode_rejected(value : @model.SchemaValue) -> Unit raise {
  try decode_Rich(value) catch {
    CodecError(_) => ()
    _ => fail("expected CodecError")
  } noraise {
    _ => fail("expected CodecError")
  }
}

///|
test "rich kinds round trip through the guest codec" {
  let value = sample("en")
  assert_true(decode_Rich(encode_Rich(value)) == value)
  ignore(decode_Rich(sample_value("g", "de")))
  ignore(decode_Rich(sample_value("g", "de", image_mime=Some("image/png"))))
  match encode_Rich(value) {
    Record(fields) =>
      assert_true(fields[4] is Binary(_, Some("application/octet-stream")))
    _ => fail("expected a record")
  }
}

///|
test "binary MIME type outside the schema is left to the server" {
  let value = sample("en", image_mime="image/gif")
  assert_true(decode_Rich(encode_Rich(value)) == value)
}

///|
test "quantity unit outside the schema is rejected on decode" {
  assert_decode_rejected(sample_value("lb", "en"))
}

///|
test "text language outside the schema is left to the server" {
  let value = sample("fr")
  assert_true(decode_Rich(encode_Rich(value)) == value)
}
"#,
    )
    .unwrap();
    let output = std::process::Command::new(
        workspace_root()
            .unwrap()
            .join("sdks/moonbit/golem_sdk/scripts/run-sdk-tests.sh"),
    )
    .arg("client")
    .current_dir(guest.path())
    .output()
    .expect("failed to run moon; is it installed?");
    assert!(
        output.status.success(),
        "guest moon test failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    moon_check_wasm(guest.path());
}

#[test]
fn guest_tool_mode_moon_checks_rich_kinds() {
    let dir = TempDir::new().unwrap();
    let target = Utf8Path::from_path(dir.path()).unwrap();
    let mut tool = schema_complete_tool();
    let body = tool.commands.nodes[0].body.as_mut().unwrap();
    body.positionals
        .fixed
        .push(tool_positional("weight", kilograms()));
    body.positionals
        .fixed
        .push(tool_positional("caption", captions()));
    body.positionals.fixed.push(tool_positional(
        "payload",
        SchemaType::binary(BinaryRestrictions::default()),
    ));
    let mut generator = MoonBitToolBridgeGenerator::new(tool, target, true).unwrap();
    generator.generate().unwrap();

    let source = std::fs::read_to_string(target.join("client/client.mbt")).unwrap();
    assert!(source.contains("@schema.Quantity[UnitKg]"), "{source}");
    assert!(source.contains("@schema.Text[TextSpec0]"), "{source}");
    moon_check_wasm(dir.path());
}

fn times_def() -> SchemaTypeDef {
    def(
        "times",
        SchemaType::record(vec![
            named_field("at", SchemaType::datetime()),
            named_field("later", SchemaType::option(SchemaType::datetime())),
            named_field("wait", SchemaType::duration()),
            named_field(
                "home",
                SchemaType::path(PathSpec {
                    direction: PathDirection::InOut,
                    kind: PathKind::Any,
                    allowed_mime_types: None,
                    allowed_extensions: None,
                }),
            ),
            named_field("site", SchemaType::url(UrlRestrictions::default())),
            named_field("tiny", SchemaType::s8()),
            named_field("small", SchemaType::s16()),
            named_field("port", SchemaType::u16()),
            named_field("pair", SchemaType::fixed_list(SchemaType::u32(), 2)),
        ]),
    )
}

/// An agent using the datetime, duration, path, url, small integer and
/// fixed-list kinds.
fn times_agent() -> AgentTypeSchema {
    agent(
        "TimesAgent",
        "moonbit",
        vec![field("start", SchemaType::datetime())],
        vec![
            method(
                "echo",
                vec![field("input", ref_to("times"))],
                Some(ref_to("times")),
            ),
            method("now", vec![], Some(SchemaType::datetime())),
            method(
                "sleep",
                vec![field("wait", SchemaType::duration())],
                Some(SchemaType::fixed_list(SchemaType::u16(), 3)),
            ),
        ],
        vec![times_def()],
        AgentMode::Durable,
    )
}

#[test]
fn external_time_path_url_and_small_kinds_use_runtime_types() {
    let pkg = GeneratedPackage::new(times_agent());
    let client = pkg.client_source();
    for expected in [
        "at : @runtime.Datetime",
        "later : @runtime.Datetime?",
        "wait : @runtime.Duration",
        "home : @runtime.Path",
        "site : @runtime.Url",
        "tiny : Int",
        "small : Int16",
        "port : UInt16",
        "pair : FixedArray[UInt]",
        "-> @runtime.Datetime raise {",
        "-> FixedArray[UInt16] raise {",
    ] {
        assert!(client.contains(expected), "missing {expected}:\n{client}");
    }
    let graph = SchemaGraph {
        defs: vec![times_def()],
        root: ref_to("times"),
    };
    let graph_json = serde_json::to_string(&serde_json::to_string(&graph).unwrap()).unwrap();
    std::fs::write(
        pkg.module_dir().join("client/times_wbtest.mbt"),
        r#"///|
fn client_rejects(f : () -> Unit raise) -> Bool {
  try f() catch {
    _ => true
  } noraise {
    _ => false
  }
}

///|
fn times_codec() -> @runtime.PublicValueCodec raise {
  @runtime.public_value_codec(__GRAPH__)
}

///|
fn sample(tiny? : Int = -128, pair? : FixedArray[UInt] = [1U, 2U]) -> Times raise {
  {
    at: @runtime.Datetime::parse("2024-01-01T12:30:00.25+02:00"),
    later: Some(@runtime.Datetime::new(-1L, 5U)),
    wait: @runtime.Duration::new(-1_500_000_000L),
    home: @runtime.Path::new("/data/in.txt"),
    site: @runtime.Url::new("https://example.com/a"),
    tiny,
    small: Int16::from_int(-32768),
    port: (65535).to_uint16(),
    pair,
  }
}

///|
fn sample_value(
  at~ : String,
  port? : Int = 1,
  pair? : Array[@runtime.SchemaValue] = [@runtime.U32Value(1U), @runtime.U32Value(2U)],
) -> @runtime.SchemaValue {
  @runtime.RecordValue([
    @runtime.DatetimeValue(at),
    @runtime.OptionValue(None),
    @runtime.DurationValue(0L),
    @runtime.PathValue("/x"),
    @runtime.UrlValue("https://example.com"),
    @runtime.S8Value(0),
    @runtime.S16Value(0),
    @runtime.U16Value(port),
    @runtime.FixedListValue(pair),
  ])
}

///|
test "time, path, url and small kinds round trip through the public codec" {
  let codec = times_codec()
  let value = sample()
  let json = codec.encode(encode_Times(value))
  assert_eq(decode_Times(codec.decode(json)), value)
  let text = json.stringify()
  assert_true(text.contains("\"2024-01-01T10:30:00.25Z\""), msg=text)
  assert_true(text.contains("\"1969-12-31T23:59:59.000000005Z\""), msg=text)
}

///|
test "runtime datetime prints canonical UTC and parses any offset" {
  inspect(@runtime.Datetime::new(0L, 0U), content="1970-01-01T00:00:00Z")
  inspect(
    @runtime.Datetime::parse("2023-12-31T23:30:00.123456789-01:30"),
    content="2024-01-01T01:00:00.123456789Z",
  )
  assert_true(
    @runtime.Datetime::parse("2024-01-01T00:00:00Z") >
    @runtime.Datetime::parse("2023-12-31T23:59:59.999999999Z"),
  )
}

///|
test "runtime datetime rejects years outside 0000..9999 and bad text" {
  for
    text in [
      "0000-01-01T00:00:00+00:01", "9999-12-31T23:59:59-00:01", "2024-02-30T00:00:00Z",
      "2024-01-01T00:00:00", "2024-01-01T00:00:00.1234567890Z",
    ] {
    assert_true(client_rejects(() => ignore(@runtime.Datetime::parse(text))), msg=text)
  }
  assert_true(client_rejects(() => ignore(@runtime.Datetime::new(253402300800L, 0U))))
  assert_true(client_rejects(() => ignore(decode_Times(sample_value(at="2024-01-01")))))
}

///|
test "s8 range and fixed-list length are checked" {
  let codec = times_codec()
  ignore(codec.encode(encode_Times(sample(tiny=127))))
  assert_true(client_rejects(() => ignore(codec.encode(encode_Times(sample(tiny=128))))))
  assert_true(client_rejects(() => ignore(codec.encode(encode_Times(sample(tiny=-129))))))
  assert_true(client_rejects(() => ignore(codec.encode(encode_Times(sample(pair=[1U]))))))
  ignore(decode_Times(sample_value(at="2024-01-01T00:00:00Z")))
  assert_true(
    client_rejects(() => ignore(decode_Times(sample_value(at="2024-01-01T00:00:00Z", pair=[])))),
  )
  assert_true(
    client_rejects(() => ignore(decode_Times(sample_value(at="2024-01-01T00:00:00Z", port=65536)))),
  )
}
"#
        .replace("__GRAPH__", &graph_json),
    )
    .unwrap();
    pkg.test_native();
}

#[test]
fn guest_time_path_url_and_small_kinds_use_sdk_types() {
    let guest = generate_without_check(times_agent(), MoonBitBridgeMode::GuestWasmRpc);
    let client = std::fs::read_to_string(guest.path().join("client/client.mbt")).unwrap();
    for expected in [
        "at : @schema.Datetime",
        "later : @schema.Datetime?",
        "wait : @schema.Duration",
        "home : @schema.Path",
        "site : @schema.Url",
        "tiny : Int",
        "small : Int16",
        "port : UInt16",
        "pair : FixedArray[UInt]",
        "-> @schema.Datetime {",
        "-> FixedArray[UInt16] {",
    ] {
        assert!(client.contains(expected), "missing {expected}:\n{client}");
    }
    assert!(!client.contains("@types.Datetime"), "{client}");
    std::fs::write(
        guest.path().join("client/times_wbtest.mbt"),
        r#"///|
fn sample(tiny? : Int = 127, pair? : FixedArray[UInt] = [1U, 2U]) -> Times raise {
  {
    at: @schema.Datetime::parse("2024-01-01T12:30:00.25+02:00"),
    later: None,
    wait: @schema.Duration::new(42L),
    home: @schema.Path::new("/data/in.txt"),
    site: @schema.Url::new("https://example.com/a"),
    tiny,
    small: Int16::from_int(32767),
    port: (0).to_uint16(),
    pair,
  }
}

///|
fn sample_value(
  at? : @types.Datetime = { seconds: 0L, nanoseconds: 0U },
  port? : UInt = 1U,
  pair? : Array[@model.SchemaValue] = [U32(1U), U32(2U)],
) -> @model.SchemaValue {
  Record([
    Datetime(at),
    Option(None),
    Duration(0L),
    Path("/x"),
    Url("https://example.com"),
    S8(0),
    S16(0),
    U16(port),
    FixedList(pair),
  ])
}

///|
fn assert_rejected(f : () -> Unit raise) -> Unit raise {
  try f() catch {
    CodecError(_) => ()
    error => fail("expected CodecError, got \{repr(error)}")
  } noraise {
    _ => fail("expected CodecError")
  }
}

///|
test "time, path, url and small kinds round trip through the guest codec" {
  let value = sample()
  let encoded = encode_Times(value)
  assert_true(decode_Times(encoded) == value)
  match encoded {
    Record(fields) => {
      assert_true(fields[0] is Datetime({ seconds: 1704105000L, nanoseconds: 250000000U }))
      assert_true(fields[2] is Duration(42L))
      assert_true(fields[3] is Path("/data/in.txt"))
      assert_true(fields[6] is S16(32767))
      assert_true(fields[8] is FixedList([U32(1U), U32(2U)]))
    }
    _ => fail("expected a record")
  }
  inspect(value.at, content="2024-01-01T10:30:00.25Z")
}

///|
test "s8 range, fixed-list length and datetime range are checked" {
  assert_rejected(() => ignore(encode_Times(sample(tiny=128))))
  assert_rejected(() => ignore(encode_Times(sample(pair=[1U, 2U, 3U]))))
  ignore(decode_Times(sample_value()))
  assert_rejected(() => ignore(decode_Times(sample_value(pair=[U32(1U)]))))
  assert_rejected(() => ignore(decode_Times(sample_value(port=65536U))))
  assert_rejected(() => {
    ignore(decode_Times(sample_value(at={ seconds: 253402300800L, nanoseconds: 0U })))
  })
}
"#,
    )
    .unwrap();
    let output = std::process::Command::new(
        workspace_root()
            .unwrap()
            .join("sdks/moonbit/golem_sdk/scripts/run-sdk-tests.sh"),
    )
    .arg("client")
    .current_dir(guest.path())
    .output()
    .expect("failed to run moon; is it installed?");
    assert!(
        output.status.success(),
        "guest moon test failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    moon_check_wasm(guest.path());
}
