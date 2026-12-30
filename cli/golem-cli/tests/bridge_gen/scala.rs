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
    agent, def, field, local_config, method, multi_agent_wrapper_2_types, multimodal, named_field,
    ref_to, single_agent_wrapper_types, variant_case,
};
use camino::Utf8Path;
use golem_cli::bridge_gen::scala::scala::{
    escape_scala_ident, is_scala_keyword, is_valid_scala_ident, to_scala_term_ident,
    unique_idents_with_reserved,
};
use golem_cli::bridge_gen::scala::tool::ScalaToolBridgeGenerator;
use golem_cli::bridge_gen::scala::{ScalaBridgeGenerator, ScalaBridgeMode, ScalaTypeName};
use golem_cli::bridge_gen::type_naming::TypeName;
use golem_cli::bridge_gen::{
    BridgeGenerator, BridgeMode, bridge_client_directory_name, tool_bridge_client_directory_name,
};
use golem_cli::sdk_overrides::workspace_root;
use golem_common::model::agent::AgentMode;
use golem_common::schema::graph::{SchemaGraph, SchemaTypeDef};
use golem_common::schema::schema_type::{
    BinaryRestrictions, PathDirection, PathKind, PathSpec, QuantitySpec, QuotaTokenSpec,
    TextRestrictions, UrlRestrictions,
};
use golem_common::schema::tool::{
    BoolFlagShape, CommandBody, CommandIndex, CommandTree, Doc, ErrorCase, ErrorKind, FlagShape,
    FlagSpec, Formatter, Globals, OptionShape, OptionSpec, Positional, Positionals,
    ResultSpec as ToolResultSpec, StreamSpec, TailPositional, Tool,
};
use golem_common::schema::{
    AgentTypeSchema, MetadataEnvelope, NamedFieldType, PermissionCardSpec, ResultSpec, SchemaType,
    TypeId,
};
use tempfile::TempDir;
use test_r::{test, test_dep};

struct GeneratedPackage {
    pub dir: TempDir,
    pub package_name: String,
}

impl GeneratedPackage {
    pub fn new(agent_type: AgentTypeSchema) -> Self {
        Self::new_with_mode(agent_type, ScalaBridgeMode::ExternalRest)
    }

    pub fn new_with_mode(agent_type: AgentTypeSchema, mode: ScalaBridgeMode) -> Self {
        let bridge_mode = match mode {
            ScalaBridgeMode::ExternalRest => BridgeMode::External,
            ScalaBridgeMode::GuestWasmRpc => BridgeMode::Guest,
        };
        let package_name = bridge_client_directory_name(&agent_type.type_name, bridge_mode);
        let dir = TempDir::new().unwrap();
        let target_dir = Utf8Path::from_path(dir.path()).unwrap();
        let package_dir = target_dir.join(&package_name);
        let mut generator =
            ScalaBridgeGenerator::new_with_mode(agent_type, &package_dir, true, mode).unwrap();
        generator.generate().unwrap();
        GeneratedPackage { dir, package_name }
    }

    pub fn package_dir(&self) -> camino::Utf8PathBuf {
        Utf8Path::from_path(self.dir.path())
            .unwrap()
            .join(&self.package_name)
    }
}

fn compile(package_dir: &Utf8Path) {
    let output = std::process::Command::new("sbt")
        .arg("--batch")
        .arg("compile")
        .current_dir(package_dir)
        .output()
        .expect("failed to run sbt; is it installed?");
    assert!(
        output.status.success(),
        "sbt compile failed in {package_dir}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn run_sbt_test(package_dir: &Utf8Path, source: &str) {
    let test_dir = package_dir.join("src/test/scala/golem/bridge/runtime");
    std::fs::create_dir_all(&test_dir).unwrap();
    std::fs::write(test_dir.join("StreamRuntimeTest.scala"), source).unwrap();
    let build_path = package_dir.join("build.sbt");
    let mut build = std::fs::read_to_string(&build_path).unwrap();
    build.push_str("\nlibraryDependencies += \"org.scalameta\" %% \"munit\" % \"1.0.2\" % Test\n");
    std::fs::write(build_path, build).unwrap();
    let output = std::process::Command::new("sbt")
        .arg("--batch")
        .arg("test")
        .current_dir(package_dir)
        .output()
        .expect("failed to run sbt");
    assert!(
        output.status.success(),
        "sbt test failed in {package_dir}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn compile_guest_if_enabled(package_dir: &Utf8Path) {
    if std::env::var_os("GOLEM_SCALA_GUEST_BRIDGE_COMPILE").is_some() {
        compile(package_dir);
    }
}

pub(super) fn doc(summary: &str) -> Doc {
    Doc {
        summary: summary.to_string(),
        description: String::new(),
        examples: vec![],
    }
}

pub(super) fn tool_body() -> CommandBody {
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

pub(super) fn command_node(name: &str) -> golem_common::schema::tool::CommandNode {
    golem_common::schema::tool::CommandNode {
        name: name.to_string(),
        aliases: vec![],
        doc: doc(name),
        http: None,
        globals: Globals::default(),
        subcommands: vec![],
        body: None,
    }
}

pub(super) fn positional(name: &str, type_: SchemaType) -> Positional {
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

pub(super) fn option(long: &str, shape: OptionShape) -> OptionSpec {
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

pub(super) fn flag(long: &str, shape: FlagShape) -> FlagSpec {
    FlagSpec {
        long: long.to_string(),
        short: None,
        aliases: vec![],
        doc: doc(long),
        shape,
        env_var: None,
    }
}

pub(super) fn grep_tool() -> Tool {
    let color_type = TypeId::from("color-mode");
    let color_ref = SchemaType::ref_to(color_type.clone());
    let mut root = command_node("grep");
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
            formatters: vec![Formatter {
                name: "json".to_string(),
                doc: doc("json"),
            }],
            default_formatter: "json".to_string(),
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
        ],
        ..tool_body()
    });
    let mut replace = command_node("replace");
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
        ..tool_body()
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

struct GeneratedToolPackage {
    pub dir: TempDir,
    pub package_name: String,
}

impl GeneratedToolPackage {
    fn new(tool: Tool) -> Self {
        let package_name = tool_bridge_client_directory_name(&tool.commands.nodes[0].name);
        let dir = TempDir::new().unwrap();
        let package_dir = Utf8Path::from_path(dir.path()).unwrap().join(&package_name);
        let mut generator = ScalaToolBridgeGenerator::new(tool, &package_dir, true).unwrap();
        generator.generate().unwrap();
        Self { dir, package_name }
    }

    fn package_dir(&self) -> camino::Utf8PathBuf {
        Utf8Path::from_path(self.dir.path())
            .unwrap()
            .join(&self.package_name)
    }
}

#[test_dep(scope = PerWorker, tagged_as = "scala_single_agent")]
fn scala_single_agent() -> GeneratedPackage {
    GeneratedPackage::new(single_agent_wrapper_types()[0].clone())
}

/// Generates a single agent bridge and compiles it with Scala 3.
#[test]
fn single_agent_compiles(#[tagged_as("scala_single_agent")] pkg: &GeneratedPackage) {
    compile(pkg.package_dir().as_path());
}

#[test]
fn native_json_clients_compile_in_both_modes() {
    let agent = crate::bridge_gen::fixtures::json_agent("scala");
    let external = GeneratedPackage::new(agent.clone());
    run_sbt_test(
        external.package_dir().as_path(),
        r#"
package golem.bridge.runtime
class StreamRuntimeTest extends munit.FunSuite {
  test("JSON stays inline through native and public codecs") {
    val codec = PublicValueCodec.fromSchemaGraphJson("""{"root":{"kind":"json","value":{}}}""")
    List("""{"b":[1,null,{"x":"y"}],"a":false}""", "[null,true]", "\"text\"", "1.5", "false", "null").foreach { text =>
      val value = SchemaValue.JsonValue(text)
      val parsed = json.Json.parse(text).toOption.get
      assertEquals(SchemaValueCodec.asJson(value), parsed)
      assertEquals(SchemaValueCodec.fromJson(SchemaValueCodec.toJson(value)), Right(value))
      assertEquals(codec.encodeApplication(value), parsed)
    }
    List("{", "", "null trailing").foreach { text =>
      intercept[BridgeException](SchemaValueCodec.asJson(SchemaValue.JsonValue(text)))
      intercept[BridgeException](codec.encode(SchemaValue.JsonValue(text)))
    }
    intercept[BridgeException](SchemaValueCodec.asJson(SchemaValue.StringValue("{}")))
    intercept[BridgeException](codec.encode(SchemaValue.StringValue("{}")))
  }
}
"#,
    );
    let guest = GeneratedPackage::new_with_mode(agent, ScalaBridgeMode::GuestWasmRpc);
    compile_guest_if_enabled(guest.package_dir().as_path());
}

#[test]
fn a2a_handler_clients_compile_in_both_modes() {
    let agent = crate::bridge_gen::fixtures::a2a_handler_agent("scala");
    let external = GeneratedPackage::new(agent.clone());
    compile(external.package_dir().as_path());
    let guest = GeneratedPackage::new_with_mode(agent, ScalaBridgeMode::GuestWasmRpc);
    compile_guest_if_enabled(guest.package_dir().as_path());
}

fn native_uuid_agent() -> AgentTypeSchema {
    agent(
        "UuidAgent",
        "scala",
        vec![field("id", SchemaType::uuid())],
        vec![
            method(
                "round-trip",
                vec![field("value", SchemaType::uuid())],
                Some(SchemaType::uuid()),
            ),
            method(
                "maybe",
                vec![field("value", SchemaType::option(SchemaType::uuid()))],
                Some(SchemaType::option(SchemaType::uuid())),
            ),
            method(
                "many",
                vec![field("values", SchemaType::list(SchemaType::uuid()))],
                Some(SchemaType::list(SchemaType::uuid())),
            ),
            method(
                "holder",
                vec![field(
                    "value",
                    SchemaType::record(vec![named_field("id", SchemaType::uuid())]),
                )],
                None,
            ),
        ],
        vec![],
        AgentMode::Durable,
    )
}

#[test]
fn native_uuid_maps_to_java_util_uuid_in_external_mode() {
    let pkg = GeneratedPackage::new(native_uuid_agent());
    let package_dir = pkg.package_dir();
    let client = std::fs::read_to_string(
        package_dir.join("src/main/scala/golem/bridge/client/uuid_agent/UuidAgentClient.scala"),
    )
    .unwrap();

    assert!(client.contains("def upsert(id: _root_.java.util.UUID)"));
    assert!(client.contains("def getById(agentId: _root_.golem.bridge.runtime.AgentId)"));
    assert!(client.contains(
        "value: _root_.java.util.UUID): _root_.scala.concurrent.Future[_root_.java.util.UUID]"
    ));
    assert!(client.contains("_root_.scala.Option[_root_.java.util.UUID]"));
    assert!(client.contains("_root_.scala.collection.immutable.List[_root_.java.util.UUID]"));
    assert!(client.contains("_root_.golem.bridge.runtime.SchemaValue.UuidValue(id)"));
    assert!(!client.contains("randomUUID()"));
    assert!(!client.contains("golem.bridge.runtime.Uuid"));
    assert!(!client.contains("_root_.golem.Uuid"));
    assert!(
        !package_dir
            .join("src/main/scala/golem/bridge/runtime/Uuid.scala")
            .exists()
    );
    compile(package_dir.as_path());
}

#[test]
fn native_uuid_maps_to_java_util_uuid_in_guest_mode() {
    let pkg = GeneratedPackage::new_with_mode(native_uuid_agent(), ScalaBridgeMode::GuestWasmRpc);
    let package_dir = pkg.package_dir();
    let client = std::fs::read_to_string(
        package_dir.join("src/main/scala/golem/bridge/client/uuid_agent/UuidAgentClient.scala"),
    )
    .unwrap();

    assert!(client.contains("def upsert(id: _root_.java.util.UUID)"));
    assert!(client.contains("def getById(agentId: _root_.golem.AgentId)"));
    assert!(client.contains("_root_.scala.Option[_root_.java.util.UUID]"));
    assert!(client.contains("_root_.scala.collection.immutable.List[_root_.java.util.UUID]"));
    assert!(client.contains("_root_.golem.schema.SchemaValue.UuidValue(id)"));
    assert!(!client.contains("golem.bridge.runtime"));
    assert!(!client.contains("_root_.golem.Uuid"));
    compile_guest_if_enabled(package_dir.as_path());
}

#[test]
fn first_class_uuid_rejects_non_canonical_strings() {
    let pkg = GeneratedPackage::new(agent(
        "UuidAgent",
        "scala",
        vec![],
        vec![method(
            "round-trip",
            vec![field("value", SchemaType::uuid())],
            Some(SchemaType::uuid()),
        )],
        vec![],
        AgentMode::Durable,
    ));

    run_sbt_test(
        pkg.package_dir().as_path(),
        r#"
package golem.bridge.runtime

class StreamRuntimeTest extends munit.FunSuite {
  test("first-class UUID codec round-trips nil and max UUIDs as lowercase hyphenated strings") {
    val values = List(
      new java.util.UUID(0L, 0L) -> "00000000-0000-0000-0000-000000000000",
      new java.util.UUID(-1L, -1L) -> "ffffffff-ffff-ffff-ffff-ffffffffffff"
    )
    values.foreach { case (uuid, text) =>
      val encoded = SchemaValueCodec.toJson(SchemaValue.UuidValue(uuid))
      assertEquals(encoded.render, s"""{"kind":"uuid","value":"$text"}""")
      assertEquals(SchemaValueCodec.render(SchemaValue.UuidValue(uuid)), encoded.render)
      assertEquals(SchemaValueCodec.fromJson(encoded), Right(SchemaValue.UuidValue(uuid)))
    }
  }
  test("first-class UUID decoder rejects non-canonical UUID strings") {
    val malformed = List(
      "000000000-0000-0000-0000-000000000000",
      "550E8400-E29B-41D4-A716-446655440000",
      "1-2-3-4-5",
      "550e8400e29b41d4a716446655440000"
    )
    malformed.foreach { value =>
      val jsonValue = json.Json.obj(
        "kind" -> json.Json.string("uuid"),
        "value" -> json.Json.string(value)
      )
      assert(SchemaValueCodec.fromJson(jsonValue).isLeft)
    }
  }
}
"#,
    );
}

/// Recursive stream leaves retain their structural position and compile to
/// nested `AgentStream` values in both inputs and outputs.
#[test]
fn public_value_validation_does_not_skip_nested_checks() {
    let pkg = GeneratedPackage::new(agent(
        "ValidationAgent",
        "scala",
        vec![],
        vec![],
        vec![],
        AgentMode::Durable,
    ));
    run_sbt_test(
        pkg.package_dir().as_path(),
        r#"
package golem.bridge.runtime

class StreamRuntimeTest extends munit.FunSuite {
  import SchemaValue.*
  test("direct tagged writer matches every node shape and exact scalar tokens") {
    val scalar = List[SchemaValue](BoolValue(true), S8Value(-128), S16Value(-32768), S32Value(Int.MinValue), S64Value(Long.MinValue), U8Value(255), U16Value(65535), U32Value(4294967295L), U64Value(-1L), CharValue(0x1f600), StringValue("\"\\\b\f\n\r\tárvíz😀"), UuidValue(java.util.UUID.fromString("00112233-4455-6677-8899-aabbccddeeff")))
    val floats = List(-0.0, 0.0, 0.1, Double.MinPositiveValue, Double.MaxValue, Double.NaN, Double.PositiveInfinity, Double.NegativeInfinity).map(F64Value.apply) ++ List(-0.0f, 0.0f, 0.1f, Float.MinPositiveValue, Float.MaxValue, Float.NaN, Float.PositiveInfinity, Float.NegativeInfinity).map(F32Value.apply)
    val containers = List[SchemaValue](RecordValue(scalar), RecordValue(Nil), TupleValue(floats), TupleValue(Nil), ListValue(scalar), ListValue(Nil), FixedListValue(List(U8Value(1))), FixedListValue(Nil), VariantValue(3, Some(ListValue(scalar))), VariantValue(0, None), EnumValue(2), FlagsValue(List(true, false, true)), FlagsValue(Nil), MapValue(List(SchemaMapEntry(StringValue("key"), OptionValue(Some(S64Value(Long.MaxValue)))))), MapValue(Nil), OptionValue(None), ResultValue(SchemaResult.Ok(None)), ResultValue(SchemaResult.Err(Some(U64Value(-1L)))), TextValue("árvíz", Some("hu")), TextValue("", None), BinaryValue(Vector(0, -1, 127).map(_.toByte), Some("application/octet-stream")), BinaryValue(Vector.empty, None), PathValue("/a\""), UrlValue("https://example.com/a?q=😀"), DatetimeValue("2026-01-01T00:00:00.123Z"), DurationValue(Long.MinValue), QuantityValue(Long.MaxValue, -9, "m/s"), StreamReferenceValue(Some("00112233-4455-4677-8899-aabbccddeeff"), None), StreamReferenceValue(None, Some("token\"😀")), UnionValue("branch\"", RecordValue(scalar)))
    for (value <- scalar ++ floats ++ containers) assertEquals(SchemaValueCodec.render(value), SchemaValueCodec.toJson(value).render)
    assertEquals(SchemaValueCodec.render(U64Value(-1L)), """{"kind":"u64","value":"18446744073709551615"}""")
    assertEquals(SchemaValueCodec.render(F32Value(-0.0f)), """{"kind":"f32","value":-0}""")
    for (invalid <- List(CharValue(-1), CharValue(0xd800), CharValue(0x110000), StreamReferenceValue(None, None), StreamReferenceValue(Some("a"), Some("b")))) {
      val oldError = intercept[BridgeException](SchemaValueCodec.toJson(invalid)).getMessage
      assertEquals(intercept[BridgeException](SchemaValueCodec.render(invalid)).getMessage, oldError)
    }
  }
  test("strings with a lone surrogate are rejected on encode and decode") {
    for (invalid <- List(StringValue("a\ud800"), StringValue("\udfff"), StringValue("\ude00\ud83d"))) {
      intercept[BridgeException](SchemaValueCodec.toJson(invalid))
      intercept[BridgeException](SchemaValueCodec.render(invalid))
    }
    val codec = PublicValueCodec.fromSchemaGraphJson("""{"root":{"kind":"string","value":{}}}""")
    intercept[BridgeException](codec.encodeApplication(StringValue("a\ud800")))
    val wire = golem.bridge.runtime.json.Json.obj("kind" -> golem.bridge.runtime.json.Json.string("string"), "value" -> golem.bridge.runtime.json.Json.string("a\ud800"))
    intercept[BridgeException](codec.decode(wire))
    assertEquals(codec.decode(codec.encode(StringValue("a\ud83d\ude00"))), StringValue("a😀"))
    assertEquals(codec.encodeApplication(StringValue("a😀")).render, "\"a😀\"")
  }
  test("every textual leaf with a lone surrogate is rejected on encode and decode") {
    import golem.bridge.runtime.json.Json
    val bad = "a\ud800"
    val leaves = List[SchemaValue](TextValue(bad, None), TextValue("ok", Some(bad)), BinaryValue(Vector.empty, Some(bad)), PathValue(bad), UrlValue(bad), QuantityValue(1, 0, bad), UnionValue(bad, StringValue("ok")))
    for (invalid <- leaves) {
      intercept[BridgeException](SchemaValueCodec.toJson(invalid))
      intercept[BridgeException](SchemaValueCodec.render(invalid))
    }
    val wires = List(
      "text" -> Json.obj("text" -> Json.string(bad)),
      "text" -> Json.obj("text" -> Json.string("ok"), "language" -> Json.string(bad)),
      "binary" -> Json.obj("bytes" -> Json.arr(Vector.empty), "mimeType" -> Json.string(bad)),
      "path" -> Json.obj("path" -> Json.string(bad)),
      "url" -> Json.obj("url" -> Json.string(bad)),
      "quantity" -> Json.obj("mantissa" -> Json.string("1"), "scale" -> Json.fromInt(0), "unit" -> Json.string(bad)),
      "union" -> Json.obj("tag" -> Json.string(bad), "body" -> SchemaValueCodec.toJson(StringValue("ok")))
    )
    for ((kind, value) <- wires) assert(SchemaValueCodec.fromJson(Json.obj("kind" -> Json.string(kind), "value" -> value)).isLeft, kind)
    val text = PublicValueCodec.fromSchemaGraphJson("""{"root":{"kind":"text","value":{"restrictions":{}}}}""")
    intercept[BridgeException](text.encodeApplication(TextValue(bad, None)))
    val url = PublicValueCodec.fromSchemaGraphJson("""{"root":{"kind":"url","value":{"restrictions":{}}}}""")
    intercept[BridgeException](url.encodeApplication(UrlValue("https://example.com/\udfff")))
    val paired = TextValue("a\ud83d\ude00", Some("en"))
    assertEquals(text.decode(text.encode(paired)), paired)
    assertEquals(SchemaValueCodec.fromJson(SchemaValueCodec.toJson(UnionValue("a😀", PathValue("😀")))), Right(UnionValue("a😀", PathValue("😀"))))
  }
  test("direct protocol writer preserves optional fields and application config JSON") {
    val config = List(AgentConfigEntry(List("nested", "\"😀"), golem.bridge.runtime.json.Json.parse("""{"zero":-0,"value":null}""").toOption.get))
    val id = AgentId.parse("0a1b2c3d-4e5f-8a6b-9c7d-0e1f2a3b4c5d").toOption.get
    val methodParameters = RecordValue(List(ListValue(List(U8Value(0), U8Value(251)))))
    val targets = List[(Option[AgentId], Option[SchemaValue], Option[String])](
      (None, Some(RecordValue(Nil)), None),
      (Some(id), None, None),
      (Some(id), None, Some("1a1b2c3d-4e5f-8a6b-9c7d-0e1f2a3b4c5d"))
    )
    for ((agentId, parameters, fingerprint) <- targets; schedule <- List(None, Some("2026-01-01T00:00:00Z"))) {
      val request = AgentInvocationRequest(agentId, parameters, "method", methodParameters, "await", schedule, fingerprint)
      val body = BridgeProtocol.renderAgentInvocationRequest(request)
      assertEquals(body, BridgeProtocol.encodeAgentInvocationRequest(request).render)
      assertEquals(body.contains("\"agentId\":\"0a1b2c3d-4e5f-8a6b-9c7d-0e1f2a3b4c5d\""), agentId.isDefined)
      assertEquals(body.contains("\"parameters\":"), parameters.isDefined)
      assertEquals(body.contains("\"expectedFingerprint\":"), fingerprint.isDefined)
      assertEquals(body.contains("\"scheduleAt\":"), schedule.isDefined)
      assert(body.contains("\"method\":\"method\""))
      assert(body.contains("\"methodParameters\":{\"kind\":\"record\""))
    }
    intercept[IllegalArgumentException](AgentInvocationRequest(None, None, "method", methodParameters, "await", None, None))
    intercept[IllegalArgumentException](AgentInvocationRequest(Some(id), Some(RecordValue(Nil)), "method", methodParameters, "await", None, None))
    for (keyed <- List(false, true)) {
      val create = CreateAgentRequest(methodParameters, config, Map("B" -> "é", "A" -> "1"), keyed)
      val body = BridgeProtocol.renderCreateAgentRequest(create)
      assertEquals(body, BridgeProtocol.encodeCreateAgentRequest(create).render)
      assert(body.contains("\"zero\":-0,\"value\":null"))
      assert(body.contains("\"env\":{\"A\":\"1\",\"B\":\"é\"}"), body)
      assert(body.endsWith(s"\"keyed\":$keyed}"), body)
    }
    assertEquals(BridgeProtocol.renderAgentKeyRequest(RecordValue(Nil)), """{"parameters":{"kind":"record","value":{"fields":[]}}}""")
  }
  test("agent references, metadata and environments decode from the server shapes") {
    val reference = BridgeProtocol.decodeAgentReference(golem.bridge.runtime.json.Json.parse("""{"agentId":"0A1B2C3D-4E5F-8A6B-9C7D-0E1F2A3B4C5D","agentFingerprint":"f"}""").toOption.get)
    assertEquals(reference, Right(AgentReference(AgentId("0a1b2c3d-4e5f-8a6b-9c7d-0e1f2a3b4c5d"), "f")))
    assert(BridgeProtocol.decodeAgentReference(golem.bridge.runtime.json.Json.parse("""{"agentId":"agent","agentFingerprint":"f"}""").toOption.get).isLeft)
    assertEquals(BridgeProtocol.decodeAgentMetadata(golem.bridge.runtime.json.Json.parse("""{"agentTypeName":"Counter","fingerprint":"f"}""").toOption.get), Right((Some("Counter"), "f")))
    assertEquals(BridgeProtocol.decodeTokenAccountId(golem.bridge.runtime.json.Json.parse("""{"accountId":"me"}""").toOption.get), Right("me"))
    val page = golem.bridge.runtime.json.Json.parse("""{"values":[
      {"account":{"id":"other"},"application":{"name":"app"},"environment":{"id":"e1","name":"env"}},
      {"account":{"id":"me"},"application":{"name":"app"},"environment":{"id":"e2","name":"other"}},
      {"account":{"id":"me"},"application":{"name":"app"},"environment":{"id":"e3","name":"env"}}
    ]}""").toOption.get
    assertEquals(BridgeProtocol.decodeVisibleEnvironmentId(page, "me", "app", "env"), Right(Some("e3")))
    assertEquals(BridgeProtocol.decodeVisibleEnvironmentId(page, "nobody", "app", "env"), Right(None))
  }
  test("buffered JSON rendering preserves escaping, order and nested signed zero") {
    val json = golem.bridge.runtime.json.Json.parse("""{"key\"\\":[-0,{"tab":"\t\n😀","integer":18446744073709551615}],"empty":[],"tail":{}}""").toOption.get
    assertEquals(json.render, """{"key\"\\":[-0,{"tab":"\t\n😀","integer":18446744073709551615}],"empty":[],"tail":{}}""")
    val tagged = TupleValue(List(F32Value(-0.0f), F64Value(Double.NaN), U64Value(-1L), StringValue("\"\\\n😀")))
    assertEquals(SchemaValueCodec.toJson(tagged).render, """{"kind":"tuple","value":{"elements":[{"kind":"f32","value":-0},{"kind":"f64","value":{"$float":"nan"}},{"kind":"u64","value":"18446744073709551615"},{"kind":"string","value":"\"\\\n😀"}]}}""")
  }
  test("validation-only traversal retains late checks and per-call budgets") {
    val codec = PublicValueCodec.fromSchemaGraphJson("""{"root":{"kind":"record","value":{"fields":[{"name":"bytes","body":{"kind":"list","value":{"element":{"kind":"u8","value":{}}}}},{"name":"maybe","body":{"kind":"option","value":{"inner":{"kind":"tuple","value":{"elements":[{"kind":"string","value":{}},{"kind":"u16","value":{}}]}}}}}]}}}""")
    val value = RecordValue(List(ListValue(List(U8Value(0), U8Value(251), U8Value(255))), OptionValue(Some(TupleValue(List(StringValue("árvíz😀"), U16Value(65535)))))))
    (0 until 2).foreach { _ => assertEquals(codec.decode(codec.encode(value)), value) }
    assertEquals(codec.encodeApplication(value).render, """{"bytes":[0,251,255],"maybe":["árvíz😀",65535]}""")
    val invalid = RecordValue(List(ListValue(List(U8Value(255))), OptionValue(Some(TupleValue(List(StringValue("ok"), U16Value(65536)))))))
    intercept[BridgeException](codec.encode(invalid))
    intercept[BridgeException](codec.decode(SchemaValueCodec.toJson(invalid)))
  }
  test("union discriminator still observes application JSON during validation") {
    val codec = PublicValueCodec.fromSchemaGraphJson("""{"root":{"kind":"list","value":{"element":{"kind":"union","value":{"spec":{"branches":[{"tag":"prefix","body":{"kind":"string","value":{}},"discriminator":{"rule":"prefix","value":{"prefix":"ok:"}}}]}}}}}}""")
    val value = ListValue(List(UnionValue("prefix", StringValue("ok:árvíz"))))
    assertEquals(codec.decode(codec.encode(value)), value)
    intercept[BridgeException](codec.encode(ListValue(List(UnionValue("prefix", StringValue("wrong"))))))
  }
  test("stream aliases are rejected with fresh bookkeeping on repeated calls") {
    val codec = PublicValueCodec.fromSchemaGraphJson("""{"root":{"kind":"list","value":{"element":{"kind":"stream","value":{"inner":{"kind":"u8","value":{}}}}}}}""")
    val stream = StreamReferenceValue(None, Some("stable-token"), None)
    val value = ListValue(List(stream))
    (0 until 2).foreach { _ => assertEquals(codec.decode(codec.encode(value)), value) }
    intercept[BridgeException](codec.encode(ListValue(List(stream, stream))))
    assertEquals(codec.decode(codec.encode(value)), value)
  }
  test("prepared recursive schemas share no invocation state and leave numeric restrictions to the server") {
    val codec = PublicValueCodec.fromSchemaGraphJson("""{"root":{"kind":"ref","value":{"id":"node"}},"defs":[{"id":"node","body":{"kind":"record","value":{"fields":[{"name":"n","body":{"kind":"u8","value":{"restrictions":{"min":{"kind":"unsigned","value":10},"max":{"kind":"unsigned","value":20}}}}},{"name":"children","body":{"kind":"list","value":{"element":{"kind":"ref","value":{"id":"node"}}}}}]}}}]}""")
    val leaf = RecordValue(List(U8Value(10), ListValue(Nil)))
    val value = RecordValue(List(U8Value(20), ListValue(List(leaf))))
    val calls = (0 until 8).map(_ => scala.concurrent.Future(codec.decode(codec.encode(value)))(scala.concurrent.ExecutionContext.global))
    calls.foreach(call => assertEquals(scala.concurrent.Await.result(call, scala.concurrent.duration.Duration(10, "seconds")), value))
    for (restricted <- List(9, 21)) {
      val outside = RecordValue(List(U8Value(15), ListValue(List(RecordValue(List(U8Value(restricted), ListValue(Nil)))))))
      assertEquals(codec.decode(codec.encode(outside)), outside)
    }
    assertEquals(codec.decode(codec.encode(value)), value)
  }
}
"#,
    );
}

#[test]
fn recursive_stream_agent_compiles() {
    let tree = SchemaType::record(vec![named_field(
        "children",
        SchemaType::list(SchemaType::option(ref_to("tree"))),
    )]);
    let streamed_tree = SchemaType::stream(Some(ref_to("tree")));
    let pkg = GeneratedPackage::new(agent(
        "RecursiveStreamAgent",
        "scala",
        vec![],
        vec![method(
            "transform",
            vec![field(
                "input",
                SchemaType::record(vec![named_field("nested", streamed_tree.clone())]),
            )],
            Some(SchemaType::tuple(vec![
                SchemaType::string(),
                SchemaType::list(streamed_tree),
            ])),
        )],
        vec![def("tree", tree)],
        AgentMode::Durable,
    ));
    compile(pkg.package_dir().as_path());
}

#[test]
fn referenced_u8_stream_uses_binary_lane_through_ref_chain() {
    let pkg = GeneratedPackage::new(agent(
        "ReferencedByteStreamAgent",
        "scala",
        vec![],
        vec![method(
            "copy",
            vec![field(
                "input",
                SchemaType::stream(Some(ref_to("ByteAlias"))),
            )],
            Some(SchemaType::stream(Some(ref_to("ByteAlias")))),
        )],
        vec![
            def("ByteAlias", ref_to("Byte")),
            def("Byte", SchemaType::u8()),
        ],
        AgentMode::Durable,
    ));
    compile(pkg.package_dir().as_path());
    let client = std::fs::read_to_string(
        pkg.package_dir().join(
            "src/main/scala/golem/bridge/client/referenced_byte_stream_agent/ReferencedByteStreamAgentClient.scala",
        ),
    )
    .unwrap();
    assert!(
        client.contains("StreamSession.input")
            && client.contains("StreamSession.output")
            && client.matches(", \"u8\",").count() >= 2,
        "stream<ref ByteAlias -> ref Byte -> u8> must use the direct packed-u8 lane:\n{client}"
    );
}

/// Executes the generated runtime's package-private state machines. This is a
/// behavioral test: it proves ACK gating/replay, strict envelope checks,
/// delivery-based queue release, and affine cancellation rather than merely
/// compiling the runtime.
#[test]
fn stream_runtime_state_semantics_execute() {
    let pkg = GeneratedPackage::new(agent(
        "StreamRuntimeAgent",
        "scala",
        vec![],
        vec![method(
            "copy",
            vec![field("input", SchemaType::stream(Some(SchemaType::u8())))],
            Some(SchemaType::stream(Some(SchemaType::u8()))),
        )],
        vec![],
        AgentMode::Durable,
    ));
    std::fs::copy(
        workspace_root()
            .unwrap()
            .join("golem-client/tests/fixtures/stream-session-v1/binary-messages.json"),
        pkg.package_dir().join("binary-messages.json"),
    )
    .unwrap();
    for fixture in ["json-messages.json", "malformed.json", "schema-values.json"] {
        std::fs::copy(
            workspace_root()
                .unwrap()
                .join("golem-client/tests/fixtures/stream-session-v1")
                .join(fixture),
            pkg.package_dir().join(fixture),
        )
        .unwrap();
    }
    run_sbt_test(
        pkg.package_dir().as_path(),
        r#"package golem.bridge.runtime

import scala.concurrent.{Await, Future}
import scala.concurrent.ExecutionContext.Implicits.global
import scala.concurrent.duration.*
import golem.bridge.runtime.AgentStreamStep.*
import golem.bridge.runtime.StreamSessionState.*
import golem.bridge.runtime.json.Json

class StreamRuntimeTest extends munit.FunSuite {
  test("accepted invocation identity is final and stable across resume") {
    val key = "00000000-0000-0000-0000-000000000123"
    val agentId = "0a1b2c3d-4e5f-8a6b-9c7d-0e1f2a3b4c5d"
    def acceptance(attempt: String = "attempt", agent: Json = Json.string(agentId), acceptedKey: String = key): Json =
      Json.parse(StreamSessionProtocol.message("invocationAccepted", Vector(
        "attemptId" -> Json.string(attempt),
        "invocationId" -> Json.string(s"weather.$acceptedKey"),
        "agentId" -> agent,
        "idempotencyKey" -> Json.string(acceptedKey), "sessionToken" -> Json.string("session"), "mappings" -> Json.arr(Vector.empty)))).toOption.get
    val message = acceptance()
    StreamSessionProtocol.validateServerMessage(message)
    val identity = StreamSessionProtocol.acceptanceIdentity(message, "attempt", None)
    assertEquals(identity, (AgentId(agentId), key))
    assertEquals(StreamSessionProtocol.acceptanceIdentity(acceptance("resume"), "resume", Some(identity)), identity)
    intercept[BridgeException](StreamSessionProtocol.acceptanceIdentity(message, "wrong", Some(identity)))
    for (changed <- List(acceptance(agent = Json.string("1a1b2c3d-4e5f-8a6b-9c7d-0e1f2a3b4c5d")), acceptance(acceptedKey = "00000000-0000-0000-0000-000000000124")))
      intercept[BridgeException](StreamSessionProtocol.acceptanceIdentity(changed, "attempt", Some(identity)))
    for (malformed <- List(Json.string("accepted-agent"), Json.obj("uuid" -> Json.string(agentId))))
      intercept[BridgeException](StreamSessionProtocol.acceptanceIdentity(acceptance(agent = malformed), "attempt", None))
    intercept[BridgeException](StreamSessionProtocol.acceptanceIdentity(acceptance(acceptedKey = "not-a-uuid"), "attempt", None))
    val missingOwner = Json.obj(Json.asObject(message).toOption.get.filterNot(_._1 == "agentId"))
    intercept[BridgeException](StreamSessionProtocol.validateServerMessage(missingOwner))
  }

  private def fixtureField(value: Json, name: String): Json =
    Json.asObject(value).toOption.get.find(_._1 == name).map(_._2).get

  private def fixtureOptionalField(value: Json, name: String): Option[Json] =
    Json.asObject(value).toOption.get.find(_._1 == name).map(_._2)

  private def fixtureType(input: Json): Json = {
    val kind = Json.asString(fixtureField(input, "kind")).toOption.get
    val empty = Json.obj(Vector.empty)
    val value = kind match {
      case "ref" => Json.obj("id" -> fixtureField(input, "name"))
      case "text" => Json.obj("restrictions" -> empty)
      case "binary" =>
        val restrictions = Vector("mimeTypes", "minBytes", "maxBytes").flatMap(name => fixtureOptionalField(input, name).map(name -> _))
        Json.obj("restrictions" -> Json.obj(restrictions))
      case "path" => Json.obj("spec" -> empty)
      case "url" => Json.obj("restrictions" -> empty)
      case "quantity" => Json.obj("spec" -> Json.obj("baseUnit" -> Json.string("kg"), "allowedSuffixes" -> Json.arr(Vector.empty)))
      case "record" =>
        val fields = Json.asArray(fixtureField(input, "fields")).toOption.get.map { field =>
          Json.obj("name" -> fixtureField(field, "name"), "body" -> fixtureType(fixtureField(field, "type")))
        }
        Json.obj("fields" -> Json.arr(fields))
      case "tuple" => Json.obj("elements" -> Json.arr(Json.asArray(fixtureField(input, "elements")).toOption.get.map(fixtureType)))
      case "list" => Json.obj("element" -> fixtureType(fixtureField(input, "element")))
      case "fixed-list" => Json.obj("element" -> fixtureType(fixtureField(input, "element")), "length" -> fixtureField(input, "length"))
      case "map" => Json.obj("key" -> fixtureType(fixtureField(input, "key")), "value" -> fixtureType(fixtureField(input, "value")))
      case "enum" => Json.obj("cases" -> fixtureField(input, "cases"))
      case "flags" => Json.obj("flags" -> fixtureField(input, "flags"))
      case "variant" =>
        val cases = Json.asArray(fixtureField(input, "cases")).toOption.get.map { item =>
          Json.obj(Vector("name" -> fixtureField(item, "name")) ++ fixtureOptionalField(item, "type").map(value => "payload" -> fixtureType(value)))
        }
        Json.obj("cases" -> Json.arr(cases))
      case "option" => Json.obj("inner" -> fixtureType(fixtureField(input, "inner")))
      case "result" =>
        val spec = Vector("ok", "err").flatMap(name => fixtureOptionalField(input, name).filter(_.render != "null").map(name -> fixtureType(_)))
        Json.obj("spec" -> Json.obj(spec))
      case "union" =>
        val branches = Json.asArray(fixtureField(input, "branches")).toOption.get.map { branch =>
          val discriminator = fixtureField(branch, "discriminator")
          Json.obj(
            "tag" -> fixtureField(branch, "name"),
            "body" -> fixtureType(fixtureField(branch, "type")),
            "discriminator" -> Json.obj("rule" -> Json.string("prefix"), "value" -> Json.obj("prefix" -> fixtureField(discriminator, "prefix")))
          )
        }
        Json.obj("spec" -> Json.obj("branches" -> Json.arr(branches)))
      case "stream" => Json.obj(Vector.empty ++ fixtureOptionalField(input, "inner").filter(_.render != "null").map(value => "inner" -> fixtureType(value)))
      case _ => empty
    }
    Json.obj("kind" -> Json.string(kind), "value" -> value)
  }

  private def fixtureGraph(vector: Json): Json = {
    val defs = fixtureOptionalField(vector, "definitions").toVector.flatMap(value => Json.asObject(value).toOption.get).map { case (id, body) =>
      Json.obj("id" -> Json.string(id), "name" -> Json.string(id), "body" -> fixtureType(body))
    }
    Json.obj("defs" -> Json.arr(defs), "root" -> fixtureType(fixtureField(vector, "schema")))
  }

  test("native value codec directly consumes the frozen schema-value fixtures") {
    val negativeZero = Json.parse("""{"kind":"f64","value":-0}""").toOption.get
    assertEquals(Json.asNumberLiteral(fixtureField(negativeZero, "value")).toOption.get, "-0")
    val negativeZeroValue = SchemaValueCodec.fromJson(negativeZero).toOption.get.asInstanceOf[SchemaValue.F64Value]
    assertEquals(java.lang.Double.doubleToRawLongBits(negativeZeroValue.value), java.lang.Double.doubleToRawLongBits(-0.0d))
    assertEquals(SchemaValueCodec.toJson(negativeZeroValue).render, """{"kind":"f64","value":-0}""")
    val exponent = Json.parse("""{"value":1e-0}""").toOption.get
    assertEquals(Json.asNumberLiteral(fixtureField(exponent, "value")).toOption.get, "1")
    val nestedNegativeZero = Json.parse("""{"text":"-0","nested":[{"value":-0.0}]}""").toOption.get
    assertEquals(Json.asString(fixtureField(nestedNegativeZero, "text")).toOption.get, "-0")
    val nested = Json.asArray(fixtureField(nestedNegativeZero, "nested")).toOption.get.head
    assertEquals(Json.asNumberLiteral(fixtureField(nested, "value")).toOption.get, "-0")
    val fixture = Json.parse(java.nio.file.Files.readString(java.nio.file.Path.of("schema-values.json"))).toOption.get
    Json.asArray(fixtureField(fixture, "vectors")).toOption.get.foreach { vector =>
      val name = Json.asString(fixtureField(vector, "name")).toOption.get
      val canonical = Json.asString(fixtureField(vector, "canonical")).toOption.get
      val codec = PublicValueCodec.fromSchemaGraphJson(fixtureGraph(vector).render)
      assertEquals(codec.encode(codec.decode(Json.parse(canonical).toOption.get)).render, canonical, name)
    }
  }

  test("native value codec directly rejects the frozen malformed schema-value fixtures") {
    val fixture = Json.parse(java.nio.file.Files.readString(java.nio.file.Path.of("malformed.json"))).toOption.get
    Json.asArray(fixtureField(fixture, "vectors")).toOption.get.foreach { vector =>
      if (Json.asString(fixtureField(vector, "lane")).toOption.get == "schema-value") {
        val name = Json.asString(fixtureField(vector, "name")).toOption.get
        val expectedCode = Json.asString(fixtureField(vector, "expectedCode")).toOption.get
        assert(Set("malformed-message", "validation-error", "stream-already-consumed").contains(expectedCode), name)
        val codec = PublicValueCodec.fromSchemaGraphJson(fixtureGraph(vector).render)
        val rejected = try {
          codec.decode(Json.parse(Json.asString(fixtureField(vector, "input")).toOption.get).toOption.get)
          false
        } catch {
          case _: BridgeException => true
        }
        assert(rejected, name)
      }
    }
  }

  test("text codec directly consumes frozen canonical and malformed fixtures") {
    val messages = Json.parse(java.nio.file.Files.readString(java.nio.file.Path.of("json-messages.json"))).toOption.get
    Json.asArray(Json.requireField(messages, "vectors").toOption.get).toOption.get.foreach { vector =>
      val canonical = Json.asString(Json.requireField(vector, "canonical").toOption.get).toOption.get
      val parsed = Json.parse(canonical).toOption.get
      assertEquals(parsed.render, canonical)
      if (Json.field(parsed, "type").flatMap(Json.asString(_).toOption).contains("stream-end")) {
        val outcome = StreamSessionProtocol.streamOutcome(fixtureField(parsed, "outcome"))
        val direction = Json.asString(fixtureField(parsed, "direction")).toOption.get
        val server = Json.asString(fixtureField(vector, "direction")).toOption.get == "server"
        if (server) assertEquals(StreamSessionProtocol.serverStreamEnd(parsed)._2, outcome)
        else assertEquals(StreamSessionProtocol.streamEnd(StreamSessionProtocol.channel(parsed), direction,
          StreamSessionProtocol.u64(parsed, "sequence"), fixtureField(parsed, "outcome")), canonical)
      }
    }
    val serverMessages = Json.asArray(Json.requireField(messages, "vectors").toOption.get).toOption.get.filter { vector =>
      Json.asString(Json.requireField(vector, "direction").toOption.get).toOption.get == "server"
    }.map { vector =>
      val name = Json.asString(Json.requireField(vector, "name").toOption.get).toOption.get
      val message = Json.parse(Json.asString(Json.requireField(vector, "canonical").toOption.get).toOption.get).toOption.get
      assertEquals(StreamSessionProtocol.validateServerMessage(message), Json.asString(Json.requireField(vector, "type").toOption.get).toOption.get, name)
      name -> message
    }.toMap
    val rejection = StreamSessionProtocol.invocationRejection(serverMessages("invocation-rejected-previous-invocation-failed"))
    assertEquals(rejection.code, "previous-invocation-failed")
    assertEquals(rejection.serverMessage, "intentional invocation failure")
    assertEquals(rejection.stderr, Some("intentional failure stderr\n"))
    assertEquals(StreamSessionProtocol.invocationRejection(serverMessages("invocation-rejected")).stderr, None)
    def failureOutcome(name: String): Json = Json.requireField(serverMessages(name), "outcome").toOption.get
    assertEquals(StreamSessionProtocol.invocationFailure(failureOutcome("invocation-finished-failure-with-stderr")),
      AgentStreamError("invocation-failed", "intentional invocation failure", Some("intentional failure stderr\n")))
    assertEquals(StreamSessionProtocol.invocationFailure(failureOutcome("invocation-finished-failure")).stderr, None)
    intercept[BridgeException](StreamSessionProtocol.validateServerMessage(Json.parse(
      """{"code":"invocation-failed","extra":"x","message":"m","retryable":false,"stderr":"e","type":"invocationRejected","version":1}""").toOption.get))
    intercept[BridgeException](StreamSessionProtocol.invocationFailure(Json.parse(
      """{"code":"invocation-failed","extra":"x","kind":"failure","message":"m","stderr":"e"}""").toOption.get))
    intercept[BridgeException](StreamSessionProtocol.invocationFailure(Json.parse(
      """{"code":"invocation-failed","kind":"failure","message":"m","stderr":1}""").toOption.get))
    val malformed = Json.parse(java.nio.file.Files.readString(java.nio.file.Path.of("malformed.json"))).toOption.get
    val invalid = Json.asArray(Json.requireField(malformed, "vectors").toOption.get).toOption.get.find { vector =>
      Json.field(vector, "name").flatMap(Json.asString(_).toOption).contains("invalid-json")
    }.get
    assert(Json.parse(Json.asString(Json.requireField(invalid, "input").toOption.get).toOption.get).isLeft)
    Json.asArray(fixtureField(malformed, "vectors")).toOption.get.foreach { vector =>
      Json.field(vector, "input").flatMap(Json.asString(_).toOption).foreach { input =>
        if (input.contains("stream-end") && Json.field(vector, "state").isEmpty) {
          val name = Json.asString(fixtureField(vector, "name")).toOption.get
          val rejected = try {
            StreamSessionProtocol.serverStreamEnd(Json.parse(input).fold(e => throw BridgeException(e), identity))
            false
          } catch { case _: BridgeException => true }
          assert(rejected, name)
        }
      }
    }
  }

  test("all typed terminals and nullable consumer details are validated") {
    val outcomes = List(
      """{"kind":"finished"}""",
      """{"kind":"consumer-cancelled"}""",
      """{"kind":"consumer-cancelled","details":null}""",
      """{"kind":"consumer-cancelled","details":"dropped"}"""
    ) ++ List("trapped", "interrupted", "resource-exhausted").map(kind =>
      s"""{"kind":"failed","error":{"kind":"$kind","message":"diagnostic"}}""") ++
      List("cancelled", "abandoned").map(kind => s"""{"kind":"failed","error":{"kind":"$kind"}}""")
    outcomes.foreach { raw =>
      val outcome = Json.parse(raw).toOption.get
      val typed = StreamSessionProtocol.streamOutcome(outcome)
      for (direction <- List("input", "output")) {
        val frame = Json.parse(StreamSessionProtocol.streamEnd(1, direction, 0, outcome)).toOption.get
        assertEquals(StreamSessionProtocol.serverStreamEnd(frame)._2, typed)
      }
    }
    for (raw <- List("""{"kind":"unknown"}""", """{"kind":"failed","error":{"kind":"unknown"}}""",
      """{"kind":"consumer-cancelled","details":42}""", """{"kind":"failed","error":{"kind":"interrupted"}}"""))
      intercept[BridgeException](StreamSessionProtocol.streamOutcome(Json.parse(raw).toOption.get))
    val graph = Json.parse("""{"root":{"kind":"u64","value":{}}}""").toOption.get
    val typed = Json.obj("graph" -> graph, "value" -> Json.parse("""{"kind":"u64","value":"18446744073709551615"}""").toOption.get)
    val failed = Json.obj("kind" -> Json.string("failed"), "error" -> Json.obj("kind" -> Json.string("failed"), "value" -> typed))
    assertEquals(StreamSessionProtocol.streamOutcome(failed), StreamOutcome.Failed(StreamError.Failed(graph, SchemaValue.U64Value(-1L))))
    val invalid = Json.obj("graph" -> graph, "value" -> Json.parse("""{"kind":"string","value":"wrong type"}""").toOption.get)
    intercept[BridgeException](StreamSessionProtocol.streamOutcome(Json.obj("kind" -> Json.string("failed"),
      "error" -> Json.obj("kind" -> Json.string("failed"), "value" -> invalid))))
    val stream = Json.parse("""{"graph":{"root":{"kind":"stream","value":{"inner":{"kind":"u8","value":{}}}}},"value":{"kind":"stream","value":{"streamToken":"token"}}}""").toOption.get
    intercept[BridgeException](StreamSessionProtocol.streamOutcome(Json.obj("kind" -> Json.string("failed"),
      "error" -> Json.obj("kind" -> Json.string("failed"), "value" -> stream))))
  }

  test("failed input terminal retains its diagnostic across detach and remap until terminal ACK") {
    val state = InputState()
    val sent = collection.mutable.ArrayBuffer.empty[Json]
    val outcome = Json.parse("""{"kind":"failed","error":{"kind":"interrupted","message":"source diagnostic"}}""").toOption.get
    state.remap(1, 0, false)
    val (terminal, channel) = state.reserve(PendingTerminal(0, outcome.render.getBytes(java.nio.charset.StandardCharsets.UTF_8).length, ch => {
      sent += Json.parse(StreamSessionProtocol.streamEnd(ch, "input", 0, outcome)).toOption.get
      Future.unit
    }))
    terminal.send(channel)
    state.detach()
    state.remap(9, 0, false).foreach { case (pending, ch) => pending.send(ch) }
    assertEquals(sent.map(StreamSessionProtocol.channel).toList, List(1L, 9L))
    sent.foreach(frame => assertEquals(StreamSessionProtocol.streamOutcome(fixtureField(frame, "outcome")),
      StreamOutcome.Failed(StreamError.Interrupted("source diagnostic"))))
    assert(!state.acknowledge(0, false))
    assert(state.acknowledge(0, true))
    assert(state.remap(11, 0, true).isEmpty)
  }

  test("retained input terminals obey stream and combined replay budgets and release only on ACK or cancellation") {
    val total = new java.util.concurrent.atomic.AtomicLong(0L)
    val first = InputState(total)
    val second = InputState(total)
    val third = InputState(total)
    val limit = StreamSessionProtocol.MaxReplayBytes
    def terminal(bytes: Int): PendingTerminal = PendingTerminal(0, bytes, _ => Future.unit)
    intercept[BridgeException](first.reserve(terminal(limit + 1)))
    assertEquals(total.get(), 0L)
    first.reserve(terminal(limit))
    second.reserve(terminal(limit))
    assertEquals(total.get(), StreamSessionProtocol.MaxSessionQueuedBytes.toLong)
    intercept[BridgeException](third.reserve(terminal(1)))
    assertEquals(total.get(), StreamSessionProtocol.MaxSessionQueuedBytes.toLong)
    first.detach()
    assert(first.remap(9, 0, false).nonEmpty)
    assert(!first.acknowledge(0, false))
    assertEquals(total.get(), StreamSessionProtocol.MaxSessionQueuedBytes.toLong)
    assert(first.acknowledge(0, true))
    third.reserve(terminal(limit))
    second.cancel()
    third.cancel()
    assertEquals(total.get(), 0L)
  }

  test("deferred failure ownership survives prefix replay and transfers its charge to the terminal") {
    val total = new java.util.concurrent.atomic.AtomicLong(0L)
    val state = InputState(total)
    val outcome = Json.parse("""{"kind":"failed","error":{"kind":"interrupted","message":"deferred diagnostic"}}""").toOption.get
    val bytes = outcome.render.getBytes(java.nio.charset.StandardCharsets.UTF_8).length
    state.remap(1, 0, false)
    state.reserve(PendingData(0, 1, 1, _ => Future.unit))
    assert(state.retainFailure(outcome))
    assertEquals(total.get(), bytes.toLong + 1)
    state.detach()
    assert(state.remap(9, 0, false).nonEmpty)
    assertEquals(state.failureOutcome, Some(outcome))
    assertEquals(total.get(), bytes.toLong + 1)
    assert(state.acknowledge(1, false))
    assertEquals(total.get(), bytes.toLong)
    state.reserve(PendingTerminal(1, bytes, _ => Future.unit))
    assertEquals(state.failureOutcome, None)
    assertEquals(total.get(), bytes.toLong)
    state.detach()
    assert(state.remap(17, 1, false).nonEmpty)
    assert(state.acknowledge(1, true))
    assertEquals(total.get(), 0L)
  }

  test("deferred diagnostic and prefix share admission and cancellation prevents a late failure reservation") {
    val total = new java.util.concurrent.atomic.AtomicLong(0L)
    val outcome = Json.parse("""{"kind":"failed","error":{"kind":"interrupted","message":"deferred diagnostic"}}""").toOption.get
    val bytes = outcome.render.getBytes(java.nio.charset.StandardCharsets.UTF_8).length
    val full = InputState(total)
    full.reserve(PendingData(0, 1, StreamSessionProtocol.MaxReplayBytes - bytes + 1, _ => Future.unit))
    intercept[BridgeException](full.retainFailure(outcome))
    full.cancel()
    assertEquals(total.get(), 0L)
    for (failureFirst <- List(false, true)) {
      val state = InputState(total)
      state.reserve(PendingData(0, 1, 1, _ => Future.unit))
      if (failureFirst) assert(state.retainFailure(outcome))
      state.cancel()
      assertEquals(state.failureOutcome, None)
      assertEquals(total.get(), 0L)
      assert(!state.retainFailure(outcome))
      assertEquals(state.failureOutcome, None)
      assertEquals(total.get(), 0L)
    }
  }

  test("output terminal queue byte boundary and release on delivery disposal and resume") {
    val limit = StreamSessionProtocol.MaxQueuedBytes
    var charged = limit
    val output = StreamSession.Output[Int](n => charged -= n)
    val outcome = StreamOutcome.Failed(StreamError.Interrupted("retained diagnostic"))
    output.offer(limit, Left(() => { charged -= limit; AgentStreamEnded(outcome) }))
    charged += 1
    intercept[BridgeException](output.offer(1, Right(() => End)))
    assertEquals(charged, limit)
    assertEquals(intercept[AgentStreamEnded](Await.result(output.pull(), 1.second)).outcome, outcome)
    assertEquals(charged, 0)
    for (dispose <- List(false, true)) {
      charged = limit
      val queued = StreamSession.Output[Int](n => charged -= n)
      queued.offer(limit, Left(() => AgentStreamEnded(outcome)))
      queued.markTerminal()
      if (dispose) Await.result(queued.drop(), 1.second) else queued.prepareResume()
      assertEquals(charged, 0)
    }
  }

  test("binary codec matches every frozen public v1 frame") {
    val fixture = Json.parse(java.nio.file.Files.readString(java.nio.file.Path.of("binary-messages.json"))).toOption.get
    val vectors = Json.asArray(Json.requireField(fixture, "vectors").toOption.get).toOption.get
    vectors.foreach { vector =>
      val name = Json.asString(Json.requireField(vector, "name").toOption.get).toOption.get
      val metadataText = Json.asString(Json.requireField(vector, "metadata").toOption.get).toOption.get
      val payloadHex = Json.asString(Json.requireField(vector, "payloadHex").toOption.get).toOption.get
      val golden = java.util.Base64.getDecoder.decode(Json.asString(Json.requireField(vector, "frameBase64").toOption.get).toOption.get).toVector
      val payload = payloadHex.grouped(2).map(Integer.parseInt(_, 16).toByte).toVector
      val actual = StreamSessionProtocol.encodeBinaryEnvelope(Json.parse(metadataText).toOption.get, payload)
      assertEquals(actual, golden, name)
    }
  }

  test("input is ACK gated and pending data is replayed on a fresh channel") {
    val sent = collection.mutable.ArrayBuffer.empty[Long]
    val replayedCounts = collection.mutable.ArrayBuffer.empty[BigInt]
    val state = InputState()
    state.remap(1, 0, false)
    def batch(first: BigInt, count: BigInt): PendingInput = PendingData(
      first,
      count,
      count.toInt,
      ch => { sent += ch; replayedCounts += count; Future.successful(()) },
      Some(high => batch(high, first + count - high))
    )
    val pending = batch(0, 3)
    val (reserved, channel) = state.reserve(pending)
    reserved.send(channel)
    assertEquals(sent.toList, List(1L))
    intercept[BridgeException](state.reserve(PendingData(3, 1, 1, _ => Future.successful(()))))
    state.remap(9, 1, false).foreach { case (p, ch) => p.send(ch) }
    assertEquals(sent.toList, List(1L, 9L))
    assertEquals(replayedCounts.toList, List(BigInt(3), BigInt(2)))
    assert(state.acknowledge(3, false))
    intercept[BridgeException](state.acknowledge(4, false))
    state.detach()
    val (detached, noChannel) = state.reserve(batch(3, 1))
    assertEquals(noChannel, 0L)
    state.remap(11, 3, false).foreach { case (p, ch) => p.send(ch) }
    assertEquals(sent.last, 11L)
    assertEquals(replayedCounts.last, BigInt(1))
  }

  test("packed u8 metadata is strict and overflow safe") {
    val metadata = StreamSessionProtocol.inputBinaryMetadata("input-u8", 7, 4, 3, None)
    assertEquals(StreamSessionProtocol.u64(metadata, "itemCount"), BigInt(3))
    intercept[BridgeException](StreamSessionProtocol.inputBinaryMetadata("input-u8", 7, StreamSessionProtocol.MaxU64, 2, None))
    intercept[BridgeException](StreamSessionProtocol.inputBinaryMetadata("input-u8", 7, 0, 1, Some("text/plain")))
    val malformed = Json.parse("""{"version":1,"type":"stream-end","direction":"output","channel":1,"sequence":"0","outcome":{"kind":"finished"},"extra":1}""").toOption.get
    intercept[BridgeException](StreamSessionProtocol.serverStreamEnd(malformed))
  }

  test("public codec uses structural, s64, and binary protocol shapes") {
    val graph = """{"root":{"kind":"record","value":{"fields":[{"name":"count","body":{"kind":"s64","value":{}}},{"name":"data","body":{"kind":"binary","value":{"restrictions":{"minBytes":2,"mimeTypes":["application/octet-stream"]}}}}]}}}"""
    val codec = PublicValueCodec.fromSchemaGraphJson(graph)
    val value = SchemaValue.RecordValue(List(
      SchemaValue.S64Value(Long.MinValue),
      SchemaValue.BinaryValue(Vector[Byte](0, -1), Some("application/octet-stream"))
    ))
    val encoded = codec.encode(value)
    assertEquals(encoded.render, """{"kind":"record","value":{"fields":[{"kind":"s64","value":"-9223372036854775808"},{"kind":"binary","value":{"bytes":[0,255],"mimeType":"application/octet-stream"}}]}}""")
    assertEquals(codec.decode(encoded), value)
    assertEquals(
      codec.decode(Json.parse("""{"kind":"record","value":{"fields":[{"kind":"s64","value":"1"},{"kind":"binary","value":{"bytes":[0],"mimeType":"text/plain"}}]}}""").toOption.get),
      SchemaValue.RecordValue(List(SchemaValue.S64Value(1), SchemaValue.BinaryValue(Vector[Byte](0), Some("text/plain"))))
    )
  }

  test("config application JSON preserves reserved-looking fields and nested sums") {
    val graph = """{"root":{"kind":"record","value":{"fields":[{"name":"kind","body":{"kind":"string","value":{}}},{"name":"value","body":{"kind":"option","value":{"inner":{"kind":"result","value":{"spec":{"ok":{"kind":"string","value":{}}}}}}}},{"name":"$option","body":{"kind":"string","value":{}}},{"name":"$result","body":{"kind":"string","value":{}}}]}}}"""
    val codec = PublicValueCodec.fromSchemaGraphJson(graph)
    val value = SchemaValue.RecordValue(List(
      SchemaValue.StringValue("application-field"),
      SchemaValue.OptionValue(Some(SchemaValue.ResultValue(SchemaResult.Ok(Some(SchemaValue.StringValue("nested")))))),
      SchemaValue.StringValue("ordinary-option-field"),
      SchemaValue.StringValue("ordinary-result-field")
    ))
    assertEquals(codec.encodeApplication(value).render, """{"kind":"application-field","value":{"ok":"nested"},"$option":"ordinary-option-field","$result":"ordinary-result-field"}""")
  }

  test("config application JSON canonicalizes scalars and rejects nested protocol-only values") {
    val f32 = PublicValueCodec.fromSchemaGraphJson("""{"root":{"kind":"f32","value":{}}}""")
    assertEquals(f32.encodeApplication(SchemaValue.F32Value(0.1f)).render, "0.10000000149011612")
    val datetime = PublicValueCodec.fromSchemaGraphJson("""{"root":{"kind":"datetime","value":{}}}""")
    assertEquals(datetime.encodeApplication(SchemaValue.DatetimeValue("2026-01-01T00:00:00.12Z")).render, "\"2026-01-01T00:00:00.120000000Z\"")
    val exceptional = PublicValueCodec.fromSchemaGraphJson("""{"root":{"kind":"option","value":{"inner":{"kind":"f64","value":{}}}}}""")
    val value = SchemaValue.OptionValue(Some(SchemaValue.F64Value(Double.NaN)))
    exceptional.decode(exceptional.encode(value))
    intercept[BridgeException](exceptional.encodeApplication(value))
  }

  test("native float codec rejects finite overflow but accepts exceptional tags") {
    assert(SchemaValueCodec.fromJson(Json.parse("""{"kind":"f32","value":1e39}""").toOption.get).isLeft)
    assert(SchemaValueCodec.fromJson(Json.parse("""{"kind":"f64","value":1e400}""").toOption.get).isLeft)
    assertEquals(
      SchemaValueCodec.fromJson(Json.parse("""{"kind":"f64","value":{"$float":"positive-infinity"}}""").toOption.get),
      Right(SchemaValue.F64Value(Double.PositiveInfinity))
    )
  }

  test("REST results validate the returned graph before the local expected schema") {
    val response = Json.parse("""{"agentId":"0a1b2c3d-4e5f-8a6b-9c7d-0e1f2a3b4c5d","idempotencyKey":"key","result":{"graph":{"root":{"kind":"u32","value":{}}},"value":{"kind":"u32","value":5}}}""").toOption.get
    val decoded = BridgeProtocol.decodeAgentInvocationResult(response).toOption.get.result.get
    assertEquals(decoded, SchemaValue.U32Value(5))
    val expected = PublicValueCodec.fromSchemaGraphJson("""{"root":{"kind":"u32","value":{"restrictions":{"min":{"kind":"unsigned","value":10}}}}}""")
    assertEquals(expected.decode(expected.encode(decoded)), decoded)
  }

  test("public codec checks quantity units, unions and integer boundaries, not restrictions") {
    val quantity = PublicValueCodec.fromSchemaGraphJson("""{"root":{"kind":"quantity","value":{"spec":{"baseUnit":"m","allowedSuffixes":["cm"],"min":{"mantissa":1,"scale":0,"unit":"m"},"max":{"mantissa":200,"scale":0,"unit":"m"}}}}}""")
    val q = SchemaValue.QuantityValue(150, 0, "cm")
    assertEquals(quantity.decode(quantity.encode(q)), q)
    assertEquals(
      quantity.decode(Json.parse("""{"kind":"quantity","value":{"mantissa":"201","scale":0,"unit":"cm"}}""").toOption.get),
      SchemaValue.QuantityValue(201, 0, "cm")
    )
    intercept[BridgeException](quantity.decode(Json.parse("""{"kind":"quantity","value":{"mantissa":"1","scale":0,"unit":"km"}}""").toOption.get))

    val bounded = PublicValueCodec.fromSchemaGraphJson("""{"root":{"kind":"u32","value":{"restrictions":{"min":{"kind":"unsigned","value":10},"max":{"kind":"unsigned","value":20}}}}}""")
    assertEquals(bounded.decode(Json.parse("""{"kind":"u32","value":9}""").toOption.get), SchemaValue.U32Value(9))

    val union = PublicValueCodec.fromSchemaGraphJson("""{"root":{"kind":"union","value":{"spec":{"branches":[{"tag":"command","body":{"kind":"string","value":{}},"discriminator":{"rule":"prefix","value":{"prefix":"cmd:"}}}]}}}}""")
    val unionValue = SchemaValue.UnionValue("command", SchemaValue.StringValue("cmd:run"))
    assertEquals(union.decode(union.encode(unionValue)), unionValue)
    intercept[BridgeException](union.decode(Json.parse("""{"kind":"union","value":{"tag":"command","body":{"kind":"string","value":"run"}}}""").toOption.get))

    val u64 = PublicValueCodec.fromSchemaGraphJson("""{"root":{"kind":"u64","value":{}}}""")
    assertEquals(u64.decode(Json.parse("""{"kind":"u64","value":"18446744073709551615"}""").toOption.get), SchemaValue.U64Value(-1L))
    val url = PublicValueCodec.fromSchemaGraphJson("""{"root":{"kind":"url","value":{"restrictions":{"allowedSchemes":["mailto"]}}}}""")
    assertEquals(url.decode(Json.parse("""{"kind":"url","value":{"url":"mailto:user@example.com"}}""").toOption.get), SchemaValue.UrlValue("mailto:user@example.com"))
  }

  test("channels preserve the complete public u32 range") {
    val mapping = Json.parse("""{"channel":4294967295,"direction":"output","streamToken":"token"}""").toOption.get
    StreamSessionProtocol.validateMapping(mapping)
    assertEquals(StreamSessionProtocol.channel(mapping), 4294967295L)
  }

  test("queue charges release on delivery and cancellation") {
    var charged = 8
    val queue = OutputQueue[Int](n => charged -= n)
    queue.offer(Delivery(3, Right(() => Item(1))))
    assertEquals(Await.result(queue.pull(), 1.second), Item(1))
    assertEquals(charged, 5)
    queue.offer(Delivery(5, Right(() => Item(2))))
    Await.result(queue.drop(), 1.second)
    assertEquals(charged, 0)
  }

  test("accepted packed output drains before a later terminal") {
    val payload = Vector(7, 11, 19)
    var charged = payload.size
    val output = StreamSession.Output[Int](n => charged -= n)
    var released = false
    def releaseBatch(): Unit = if (!released) { released = true; charged -= payload.size }
    def delivery(index: Int): () => AgentStreamStep[Int] = () => {
      if (index + 1 < payload.size)
        assert(output.continueAccepted(payload.size, Right(delivery(index + 1))))
      else releaseBatch()
      Item(payload(index))
    }
    output.offer(payload.size, Right(delivery(0)))
    output.offer(0, Right(() => End))
    output.markTerminal()

    assertEquals(Await.result(output.pull(), 1.second), Item(7))
    assertEquals(Await.result(output.pull(), 1.second), Item(11))
    assertEquals(Await.result(output.pull(), 1.second), Item(19))
    assertEquals(Await.result(output.pull(), 1.second), End)
    assertEquals(charged, 0)
    charged += 1
    intercept[BridgeException](output.offer(1, Right(() => Item(23))))
    assertEquals(charged, 0)
  }

  test("stopping after a protocol terminal records local consumer state without cancelling remotely") {
    var cancelled = 0
    val output = StreamSession.Output[Int](_ => ())
    output.cancelWith = _ => { cancelled += 1; Future.successful(()) }
    output.offer(0, Right(() => End))
    output.markTerminal()

    Await.result(output.drop(), 1.second)
    assertEquals(cancelled, 0)
    assert(!output.continueAccepted(0, Right(() => Item(1))))
  }

  test("stream consumption and cancellation are affine") {
    var cancelled = 0
    val stream = AgentStream.fromPull[Int](() => Future.successful(End), () => { cancelled += 1; Future.successful(()) })
    val consumer = Await.result(stream.consume(), 1.second)
    intercept[Throwable](Await.result(stream.consume(), 1.second))
    Await.result(consumer.cancel(), 1.second)
    Await.result(consumer.cancel(), 1.second)
    assertEquals(cancelled, 1)
  }
}
"#,
    );
}

#[test]
fn invocation_input_acquires_scala_stream_ownership_immediately() {
    let pkg = GeneratedPackage::new(agent(
        "AffineInputAgent",
        "scala",
        vec![],
        vec![method(
            "consume",
            vec![field("input", SchemaType::stream(Some(SchemaType::u8())))],
            None,
        )],
        vec![],
        AgentMode::Durable,
    ));
    run_sbt_test(
        pkg.package_dir().as_path(),
        r#"package golem.bridge.runtime

import scala.concurrent.{Await, Future}
import scala.concurrent.ExecutionContext.Implicits.global
import scala.concurrent.duration.*
import golem.bridge.runtime.AgentStreamStep.End

class StreamRuntimeTest extends munit.FunSuite {
  test("input ownership moves into an invocation during registration") {
    val stream = AgentStream.fromPull[Int](() => Future.successful(End))
    val codec = PublicValueCodec.fromSchemaGraphJson(
      """{"root":{"kind":"tuple","value":{"elements":[]}}}"""
    )
    val resolved = ResolvedAgent(
      Configuration(GolemServer.Custom("ftp://invalid", "token"), "app", "env", global),
      "AffineInputAgent",
      Some(SchemaValue.TupleValue(List.empty)),
      None,
    )
    val invocation = StreamSession.invoke(
      resolved,
      "consume",
      () => {
        StreamSession.input[Int](
          stream,
          value => SchemaValue.U8Value(value),
          "u8",
          PublicValueCodec.fromSchemaGraphJson(
            """{"root":{"kind":"u8","value":{}}}"""
          ),
        )
        SchemaValue.TupleValue(List.empty)
      },
      codec,
      codec,
      None,
    )._1

    intercept[Throwable](Await.result(stream.consume(), 1.second))
    Await.ready(invocation, 1.second)
    assert(invocation.value.exists(_.isFailure))
  }
}
"#,
    );
}

#[test]
fn stream_resume_rejection_takes_over_scala_session() {
    let pkg = GeneratedPackage::new(agent(
        "RecoveryAgent",
        "scala",
        vec![],
        vec![method("run", vec![], None)],
        vec![],
        AgentMode::Durable,
    ));
    run_sbt_test(
        pkg.package_dir().as_path(),
        include_str!("scala_session_recovery.scala"),
    );
}

#[test]
fn stream_reconnect_window_and_cancellation_execute() {
    let pkg = GeneratedPackage::new(agent(
        "StreamerAgent",
        "scala",
        vec![],
        vec![
            method("run", vec![], None),
            method(
                "numbers",
                vec![],
                Some(SchemaType::stream(Some(SchemaType::u32()))),
            ),
        ],
        vec![],
        AgentMode::Durable,
    ));
    run_sbt_test(
        pkg.package_dir().as_path(),
        include_str!("scala_reconnect_window.scala"),
    );
}

/// The generated project lays out the static runtime and the per-agent client
/// in the expected packages.
#[test]
fn generated_project_layout_is_correct() {
    let pkg = GeneratedPackage::new(agent(
        "CounterAgent",
        "scala",
        vec![field("name", SchemaType::string())],
        vec![method("increment", vec![], Some(SchemaType::f64()))],
        vec![],
        AgentMode::Durable,
    ));
    let dir = pkg.package_dir();

    assert!(dir.join("build.sbt").exists(), "build.sbt is missing");
    assert!(
        dir.join("project/build.properties").exists(),
        "project/build.properties is missing"
    );

    let runtime_root = dir.join("src/main/scala/golem/bridge/runtime");
    for runtime_file in [
        "SchemaValue.scala",
        "SchemaValueCodec.scala",
        "Configuration.scala",
        "GolemServer.scala",
        "BridgeException.scala",
        "AgentId.scala",
        "AgentStream.scala",
        "StreamSession.scala",
        "StreamSessionProtocol.scala",
        "StreamSessionState.scala",
        "json/Json.scala",
    ] {
        assert!(
            runtime_root.join(runtime_file).exists(),
            "runtime file {runtime_file} is missing"
        );
    }

    let client_path =
        dir.join("src/main/scala/golem/bridge/client/counter_agent/CounterAgentClient.scala");
    assert!(client_path.exists(), "generated client object is missing");
    let client_source = std::fs::read_to_string(&client_path).unwrap();
    assert!(client_source.contains("package golem.bridge.client.counter_agent"));
    assert!(client_source.contains("object CounterAgentClient"));
    assert!(client_source.contains("\"CounterAgent\""));
    assert!(
        client_source.contains(".encode(__value)"),
        "generated REST result must be validated against its local expected schema: {client_source}"
    );

    let build_sbt = std::fs::read_to_string(dir.join("build.sbt")).unwrap();
    assert!(build_sbt.contains("scalaVersion := \"3.8.2\""));
    assert!(!build_sbt.contains("crossScalaVersions"));
    assert!(build_sbt.contains("counter-agent-client"));
}

/// Guest-only implementation temporaries must not rename public parameters in
/// the external REST generator.
#[test]
fn guest_only_temporary_parameter_names_are_mode_scoped() {
    let agent_type = agent(
        "ExternalAgent",
        "scala",
        vec![],
        vec![method(
            "echo",
            vec![
                field("__decoded", SchemaType::string()),
                field("__invocation", SchemaType::string()),
            ],
            Some(SchemaType::string()),
        )],
        vec![],
        AgentMode::Durable,
    );
    let pkg = GeneratedPackage::new(agent_type.clone());
    let client_path = pkg
        .package_dir()
        .join("src/main/scala/golem/bridge/client/external_agent/ExternalAgentClient.scala");
    let client = std::fs::read_to_string(client_path).unwrap();

    assert!(
        client.contains(
            "def apply(__decoded: _root_.scala.Predef.String, __invocation: _root_.scala.Predef.String)"
        ),
        "ExternalRest public parameters were renamed:\n{client}"
    );

    let guest = GeneratedPackage::new_with_mode(agent_type, ScalaBridgeMode::GuestWasmRpc);
    let guest_client = std::fs::read_to_string(
        guest
            .package_dir()
            .join("src/main/scala/golem/bridge/client/external_agent/ExternalAgentClient.scala"),
    )
    .unwrap();
    assert!(guest_client.contains(
        "def apply(__decoded_2: _root_.scala.Predef.String, __invocation_2: _root_.scala.Predef.String, signal: _root_.golem.CancellationSignal = _root_.golem.CancellationSignal.never)"
    ));
}

/// Guest Scala bridge projects skip embedding the external REST runtime and
/// depend on the Scala SDK's guest runtime instead, so the generated client must
/// not refer to the external-only `golem.bridge.runtime` package.
#[test]
fn guest_direct_clients_use_prepared_concrete_codecs_for_recursive_values() {
    for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
        let pkg = GeneratedPackage::new_with_mode(
            agent(
                "DirectAgent",
                "scala",
                vec![field("name", SchemaType::string())],
                vec![
                    method(
                        "echo",
                        vec![field("tree", ref_to("tree"))],
                        Some(ref_to("tree")),
                    ),
                    method(
                        "bytes",
                        vec![field("__inputCodec", SchemaType::list(SchemaType::u8()))],
                        Some(SchemaType::list(SchemaType::u8())),
                    ),
                    method(
                        "fixed",
                        vec![field("bytes", SchemaType::fixed_list(SchemaType::u8(), 2))],
                        Some(SchemaType::fixed_list(SchemaType::u8(), 2)),
                    ),
                ],
                vec![def(
                    "tree",
                    SchemaType::record(vec![named_field(
                        "children",
                        SchemaType::list(SchemaType::option(ref_to("tree"))),
                    )]),
                )],
                mode,
            ),
            ScalaBridgeMode::GuestWasmRpc,
        );
        let source = std::fs::read_to_string(
            pkg.package_dir()
                .join("src/main/scala/golem/bridge/client/direct_agent/DirectAgentClient.scala"),
        )
        .unwrap();
        assert!(source.contains(
            "private lazy val __inputCodec = _root_.golem.schema.wire.ConcreteCodec.record"
        ));
        assert!(
            source.contains("ConcreteCodec.derived[_root_.golem.bridge.client.direct_agent.Tree]")
        );
        assert!(source.contains(
            "__outputCodec.decode(_root_.golem.host.SchemaWireInterop.valueTreeFromJs(__tree))"
        ));
        assert!(source.contains(
            "AgentClientRuntime.awaitedWireInput(__scopeCard, __cancelSignal)(methodParameters("
        ));
        assert!(source.contains(
            "__inputCodec_2: _root_.scala.collection.immutable.List[_root_.golem.UByte]"
        ));
        assert!(source.contains(
            "AgentClientRuntime.awaitedValueInput(__scopeCard, __cancelSignal)(methodParameters(bytes))"
        ));
        compile_guest_if_enabled(pkg.package_dir().as_path());
    }
}

#[test]
fn guest_wasm_rpc_does_not_emit_external_rest_runtime_references() {
    let pkg = GeneratedPackage::new_with_mode(
        agent(
            "CounterAgent",
            "scala",
            vec![field("name", SchemaType::string())],
            vec![method("increment", vec![], Some(SchemaType::f64()))],
            vec![],
            AgentMode::Durable,
        ),
        ScalaBridgeMode::GuestWasmRpc,
    );
    let dir = pkg.package_dir();

    assert!(
        !dir.join("src/main/scala/golem/bridge/runtime").exists(),
        "guest bridge must not embed the external REST runtime"
    );

    let client_path =
        dir.join("src/main/scala/golem/bridge/client/counter_agent/CounterAgentClient.scala");
    let client_source = std::fs::read_to_string(&client_path).unwrap();
    assert!(
        !client_source.contains("golem.bridge.runtime"),
        "guest bridge client references the external REST runtime package:\n{client_source}"
    );

    let build_sbt = std::fs::read_to_string(dir.join("build.sbt")).unwrap();
    assert!(build_sbt.contains("golem-scala-core"));
    assert!(build_sbt.contains("golem-scala-model"));
    assert!(build_sbt.contains("ScalaJSPlugin"));
}

#[test]
fn guest_recursive_stream_matrix_compiles() {
    for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
        let mut schema = crate::bridge_gen::fixtures::guest_streaming_agent_type("scala");
        schema.mode = mode;
        let pkg = GeneratedPackage::new_with_mode(schema, ScalaBridgeMode::GuestWasmRpc);
        let dir = pkg.package_dir();
        let source = std::fs::read_to_string(dir.join(
            "src/main/scala/golem/bridge/client/guest_streaming_agent/GuestStreamingAgentClient.scala",
        )).unwrap();
        assert!(source.contains("_root_.golem.schema.AgentStream["));
        assert!(
            source.contains("_root_.golem.schema.AgentStream[_root_.golem.schema.AgentStream[")
        );
        assert!(source.contains("AgentStream.intoSchema["));
        assert!(source.contains("AgentStream.fromSchema["));
        assert!(source.contains("new _root_.golem.schema.IntoSchema["));
        assert!(source.contains("new _root_.golem.schema.FromSchema["));
        assert!(source.contains("SchemaRpcCodec.decodeResultAsync"));
        assert!(!source.contains("StreamSession"));
        assert!(!source.contains("golem.bridge.runtime"));
        // Only the stream-free status method retains fire-and-forget forms.
        assert_eq!(source.matches("def trigger(").count(), 1);
        assert_eq!(source.matches("def scheduleAt(").count(), 1);
        assert!(!source.contains("def scheduleCancelableAt("));
        assert!(!source.contains("def cancelable("));
        compile_guest_if_enabled(dir.as_path());
    }
}

#[test]
fn guest_untyped_stream_is_rejected() {
    let schema = agent(
        "UntypedStream",
        "scala",
        vec![],
        vec![method(
            "invalid",
            vec![field("input", SchemaType::stream(None))],
            None,
        )],
        vec![],
        AgentMode::Durable,
    );
    let dir = TempDir::new().unwrap();
    let result = ScalaBridgeGenerator::new_with_mode(
        schema,
        Utf8Path::from_path(dir.path()).unwrap(),
        true,
        ScalaBridgeMode::GuestWasmRpc,
    )
    .and_then(|mut generator| generator.generate());
    assert!(format!("{:#}", result.unwrap_err()).contains("require an element schema"));
}

/// Guest agent bridges expose the Scala SDK RPC surface: constructors resolve
/// remote agents through `RemoteAgentClient`, methods invoke Wasm RPC via
/// `invokeAndAwait`, `trigger` and `schedule`, and the generated Scala.js build is ready for a real
/// compile once the in-tree Scala SDK has been published locally.
#[test]
fn guest_agent_client_surface_targets_scala_sdk_rpc() {
    let pkg = GeneratedPackage::new_with_mode(
        agent(
            "CounterAgent",
            "scala",
            vec![field("name", SchemaType::string())],
            vec![method(
                "increment",
                vec![field("amount", SchemaType::u32())],
                Some(SchemaType::u32()),
            )],
            vec![],
            AgentMode::Durable,
        ),
        ScalaBridgeMode::GuestWasmRpc,
    );
    let dir = pkg.package_dir();
    let client_path =
        dir.join("src/main/scala/golem/bridge/client/counter_agent/CounterAgentClient.scala");
    let client_source = std::fs::read_to_string(&client_path).unwrap();

    assert!(client_source.contains("object CounterAgentClient"));
    assert!(client_source.contains("trait CounterAgentRemote"));
    assert!(
        client_source.contains("def upsert(name: _root_.scala.Predef.String): _root_.scala.concurrent.Future[CounterAgentRemote]")
    );
    assert!(!client_source.contains("sealed trait UnstructuredText"));
    assert!(client_source.contains("CounterAgentRemote"));
    assert!(client_source.contains(
        "_root_.golem.runtime.rpc.AgentIdentity.upsert(agentTypeName, constructorPayload)"
    ));
    assert!(client_source.contains(
        "_root_.golem.runtime.rpc.AgentIdentity.create(agentTypeName, constructorPayload, options)"
    ));
    assert!(
        client_source.contains("def getById(agentId: _root_.golem.AgentId): _root_.scala.concurrent.Future[CounterAgentRemote] =")
    );
    assert!(client_source.contains(
        "def agentId(): _root_.scala.concurrent.Future[_root_.golem.AgentId] = resolved.agentId()"
    ));
    assert!(client_source.contains("resolved.invokeAndAwait(\"increment\""));
    assert!(client_source.contains(
        "def trigger(amount: _root_.golem.UInt): _root_.scala.concurrent.Future[_root_.golem.runtime.rpc.Invocation[_root_.golem.UInt]]"
    ));
    assert!(client_source.contains(
        "def scheduleAt(amount: _root_.golem.UInt, when: _root_.java.time.Instant): _root_.scala.concurrent.Future[_root_.golem.runtime.rpc.Invocation[_root_.golem.UInt]]"
    ));
    assert!(
        client_source.contains("resolved.trigger[_root_.golem.UInt](\"increment\", parameters)")
    );
    for removed in [
        "def cancelable(",
        "def scheduleCancelableAt(",
        "CancellationToken",
        "asyncInvokeAndAwait",
        "InvocationReceipt",
    ] {
        assert!(
            !client_source.contains(removed),
            "removed API {removed} is generated:\n{client_source}"
        );
    }
    assert!(client_source.contains("_root_.golem.host.SchemaWireInterop.valueTreeToJs"));
    assert!(client_source.contains("_root_.golem.host.SchemaWireInterop.valueTreeFromJs"));
    assert!(client_source.contains("ConcreteCodec.derived[_root_.golem.UInt]"));
    assert!(!client_source.contains("SchemaRpcCodec.encodeValue"));
    assert!(!client_source.contains("SchemaRpcCodec.decodeValue"));
    assert!(!client_source.contains("Bridge.createAgent"));
    assert!(!client_source.contains("golem.bridge.runtime"));

    let build_sbt = std::fs::read_to_string(dir.join("build.sbt")).unwrap();
    assert!(build_sbt.contains("enablePlugins(ScalaJSPlugin)"));
    assert!(build_sbt.contains("scalaJSUseMainModuleInitializer := false"));
    assert!(build_sbt.contains("ModuleKind.ESModule"));
    assert!(dir.join("project/plugins.sbt").exists());

    compile_guest_if_enabled(dir.as_path());
}

/// Awaited guest calls take a borrowed scope card per call or as a client
/// default; fire-and-forget and scheduled calls never carry one, and agent
/// members cannot shadow the new client members.
#[test]
fn guest_awaited_calls_take_a_scope_card_and_reserve_its_member_names() {
    for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
        let pkg = GeneratedPackage::new_with_mode(
            agent(
                "ScopedAgent",
                "scala",
                vec![field("name", SchemaType::string())],
                vec![
                    method(
                        "send",
                        vec![
                            field("card", SchemaType::permission_card(Default::default())),
                            field("__scopeCard", SchemaType::u32()),
                            field("__await", SchemaType::u32()),
                            field("__invocation", SchemaType::u32()),
                        ],
                        Some(ref_to("golem-scope-card-call")),
                    ),
                    method(
                        "withDefaultScopeCard",
                        vec![field("amount", SchemaType::u32())],
                        Some(SchemaType::u32()),
                    ),
                    method("withoutDefaultScopeCard", vec![], None),
                    method("bindRemote", vec![], None),
                    method("resolved", vec![], None),
                    method("__defaultScopeCard", vec![], None),
                ],
                vec![def(
                    "golem-scope-card-call",
                    SchemaType::record(vec![named_field("value", SchemaType::string())]),
                )],
                mode,
            ),
            ScalaBridgeMode::GuestWasmRpc,
        );
        let dir = pkg.package_dir();
        let source = std::fs::read_to_string(
            dir.join("src/main/scala/golem/bridge/client/scoped_agent/ScopedAgentClient.scala"),
        )
        .unwrap();
        let scope_card = "_root_.golem.host.PermissionsApi.ScopeCard";

        assert!(source.contains(&format!(
            "def withDefaultScopeCard(card: {scope_card}): ScopedAgentRemote\n"
        )));
        assert!(source.contains("def withoutDefaultScopeCard: ScopedAgentRemote\n"));
        assert!(source.contains(&format!(
            "def withScopeCard(card: {scope_card}): GolemScopeCardCall = new GolemScopeCardCall(card)"
        )));
        assert!(source.contains(&format!(
            "final class GolemScopeCardCall private[SendRemoteMethod] (__attachedScopeCard: {scope_card})"
        )));
        assert!(
            source.contains("AgentClientRuntime.awaitedValueInput(__scopeCard, __cancelSignal)")
        );
        assert!(source.contains("__input.call(resolved."));
        // User parameters named like internal parameters are renamed.
        for param in ["__scopeCard", "__await", "__invocation"] {
            assert!(
                source.contains(&format!("{param}_2: _root_.golem.UInt")),
                "{param} is not renamed"
            );
        }
        // Agent methods named like members of the remote trait or names in
        // scope in `bindRemote` are renamed.
        for name in [
            "withDefaultScopeCard",
            "withoutDefaultScopeCard",
            "bindRemote",
            "resolved",
            "__defaultScopeCard",
        ] {
            assert!(
                source.contains(&format!("val {name}_2: ")),
                "{name} is not renamed"
            );
            assert!(
                !source.contains(&format!("val {name}: ")),
                "{name} is not renamed"
            );
        }
        // The user record named like the scoped-call class is referenced by its
        // rooted name.
        assert!(source.contains("_root_.golem.bridge.client.scoped_agent.GolemScopeCardCall"));
        assert!(source.contains("final case class GolemScopeCardCall("));
        // Fire-and-forget and scheduled calls take no scope card.
        let unscoped: Vec<&str> = source
            .lines()
            .filter(|line| {
                line.contains("resolved.trigger")
                    || line.contains("resolved.schedule")
                    || line.contains("def trigger(")
                    || line.contains("def scheduleAt(")
            })
            .collect();
        // One trigger per agent method.
        assert_eq!(
            unscoped
                .iter()
                .filter(|line| line.contains("def trigger("))
                .count(),
            6
        );
        for line in unscoped {
            assert!(!line.contains("__scopeCard)"), "{line}");
            assert!(!line.contains("__scopeCard:"), "{line}");
            assert!(!line.contains("PermissionsApi.ScopeCard"), "{line}");
        }

        compile_guest_if_enabled(dir.as_path());
    }
}

/// Ephemeral guest agents expose only `upsert`, whose invocations each run on a
/// new one-shot instance and return its metadata, matching the SDK-generated client.
#[test]
fn guest_ephemeral_agent_uses_per_invocation_identity() {
    let pkg = GeneratedPackage::new_with_mode(
        {
            let mut agent_type = agent(
                "EphemeralAgent",
                "scala",
                vec![field("name", SchemaType::string())],
                vec![method("ping", vec![], None)],
                vec![],
                AgentMode::Ephemeral,
            );
            agent_type.config = vec![local_config(vec!["region"], SchemaType::string())];
            agent_type
        },
        ScalaBridgeMode::GuestWasmRpc,
    );
    let dir = pkg.package_dir();
    let client_source = std::fs::read_to_string(
        dir.join("src/main/scala/golem/bridge/client/ephemeral_agent/EphemeralAgentClient.scala"),
    )
    .unwrap();

    assert!(
        client_source
            .contains("def upsert(name: _root_.scala.Predef.String): _root_.scala.concurrent.Future[EphemeralAgentRemote] ="),
        "ephemeral guest agent must expose upsert:\n{client_source}"
    );
    assert!(client_source.contains(
        "_root_.golem.runtime.rpc.AgentIdentity.upsert(agentTypeName, constructorPayload)"
    ));
    for absent in [
        "def create(",
        "def getById(",
        "def agentId",
        "Phantom",
        "WithConfig",
    ] {
        assert!(
            !client_source.contains(absent),
            "unexpected {absent}:\n{client_source}"
        );
    }
    assert!(client_source.contains("Future[EphemeralAgentRemote]"));
    assert!(client_source.contains("_root_.golem.runtime.rpc.InvocationResult[_root_.scala.Unit]"));
    assert!(client_source.contains("InvocationResult(__invocation.metadata, __decoded)"));
    assert!(client_source.contains(
        "_root_.scala.concurrent.Future[_root_.golem.runtime.rpc.Invocation[_root_.scala.Unit]]"
    ));
    assert!(client_source.contains("resolved.invokeAndAwait("));
    assert!(client_source.contains("resolved.trigger[_root_.scala.Unit]("));
    assert!(client_source.contains("resolved.schedule[_root_.scala.Unit]("));
    for removed in [
        "CancelableAsyncInvocation",
        "InvocationReceipt",
        "CancellationToken",
    ] {
        assert!(
            !client_source.contains(removed),
            "unexpected {removed}:\n{client_source}"
        );
    }
    assert!(client_source.contains("EphemeralAgentRemote"));

    compile_guest_if_enabled(dir.as_path());
}

#[test]
fn guest_durable_constructors_use_agent_identity() {
    let pkg = GeneratedPackage::new_with_mode(
        {
            let mut agent_type = agent(
                "DurableAgent",
                "scala",
                vec![field("name", SchemaType::string())],
                vec![method("ping", vec![], None)],
                vec![],
                AgentMode::Durable,
            );
            agent_type.config = vec![local_config(vec!["region"], SchemaType::string())];
            agent_type
        },
        ScalaBridgeMode::GuestWasmRpc,
    );
    let dir = pkg.package_dir();
    let client_source = std::fs::read_to_string(
        dir.join("src/main/scala/golem/bridge/client/durable_agent/DurableAgentClient.scala"),
    )
    .unwrap();

    for expected in [
        "def upsert(name: _root_.scala.Predef.String): _root_.scala.concurrent.Future[DurableAgentRemote] =",
        "def create(name: _root_.scala.Predef.String, keyed: _root_.scala.Boolean = false, region: _root_.scala.Option[_root_.scala.Predef.String] = _root_.scala.None, env: _root_.scala.Predef.Map[_root_.scala.Predef.String, _root_.scala.Predef.String] = _root_.scala.Predef.Map.empty): _root_.scala.concurrent.Future[DurableAgentRemote] =",
        "_root_.golem.runtime.rpc.CreateOptions(keyed, agentConfig, env)",
        "_root_.golem.runtime.rpc.AgentIdentity.create(agentTypeName, constructorPayload, options)",
        "def getById(agentId: _root_.golem.AgentId): _root_.scala.concurrent.Future[DurableAgentRemote] =",
        "_root_.golem.runtime.rpc.AgentIdentity.getById(agentTypeName, agentId)",
        "def agentId(): _root_.scala.concurrent.Future[_root_.golem.AgentId] = resolved.agentId()",
    ] {
        assert!(
            client_source.contains(expected),
            "missing {expected}:\n{client_source}"
        );
    }
    assert!(!client_source.contains("generateIdempotencyKey"));
    assert!(!client_source.contains("randomUUID()"));
    assert!(!client_source.contains("Phantom"));

    compile_guest_if_enabled(dir.as_path());
}

#[test]
fn guest_generation_compiles_nested_named_and_multimodal_host_managed_capabilities() {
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
        variant_case("secret", Some(SchemaType::secret(Default::default()))),
        variant_case("quota", Some(SchemaType::quota_token(Default::default()))),
        variant_case(
            "permission",
            Some(SchemaType::permission_card(Default::default())),
        ),
    ]);
    let pkg = GeneratedPackage::new_with_mode(
        agent(
            "CapabilityAgent",
            "scala",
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
        ),
        ScalaBridgeMode::GuestWasmRpc,
    );
    let dir = pkg.package_dir();
    let source = std::fs::read_to_string(
        dir.join("src/main/scala/golem/bridge/client/capability_agent/CapabilityAgentClient.scala"),
    )
    .unwrap();

    assert!(source.contains("_root_.golem.schema.GuestSecretHandle"));
    assert!(source.contains("_root_.golem.host.QuotaApi.QuotaToken"));
    assert!(!source.contains("GuestPermissionCardHandle"));
    assert!(source.contains("_root_.golem.host.PermissionsApi.PermissionCard"));
    assert!(source.contains("_root_.golem.schema.SchemaValue.SecretValue("));
    assert!(source.contains("_root_.golem.schema.SchemaValue.QuotaTokenHandle("));
    assert!(source.contains("_root_.golem.host.PermissionsApi.PermissionCard.intoSchema.toValue("));
    assert!(
        source.contains("_root_.golem.host.PermissionsApi.PermissionCard.fromSchema.fromValue(")
    );
    assert!(source.contains("final case class CapabilityEnvelope("));
    assert!(source.contains("sealed trait Multimodal0"));

    compile_guest_if_enabled(dir.as_path());
}

#[test]
fn guest_generation_maps_polymorphic_permission_cards_to_template_cards() {
    let template = SchemaType::permission_card(PermissionCardSpec { polymorphic: true });
    let concrete = SchemaType::permission_card(PermissionCardSpec { polymorphic: false });
    let pkg = GeneratedPackage::new_with_mode(
        agent(
            "CardKindAgent",
            "scala",
            vec![],
            vec![
                method(
                    "keepTemplateList",
                    vec![field("cards", SchemaType::list(template.clone()))],
                    Some(SchemaType::list(template.clone())),
                ),
                method(
                    "keepTemplate",
                    vec![field("card", template.clone())],
                    Some(template),
                ),
                method(
                    "keepConcrete",
                    vec![field("card", concrete.clone())],
                    Some(concrete),
                ),
            ],
            vec![],
            AgentMode::Durable,
        ),
        ScalaBridgeMode::GuestWasmRpc,
    );
    let dir = pkg.package_dir();
    let source = std::fs::read_to_string(
        dir.join("src/main/scala/golem/bridge/client/card_kind_agent/CardKindAgentClient.scala"),
    )
    .unwrap();

    let template_card = "_root_.golem.host.PermissionsApi.PolymorphicPermissionCard";
    let concrete_card = "_root_.golem.host.PermissionsApi.PermissionCard";
    let template_start = source
        .find("final class KeepTemplateRemoteMethod")
        .unwrap_or_else(|| panic!("missing KeepTemplateRemoteMethod in:\n{source}"));
    let concrete_start = source
        .find("final class KeepConcreteRemoteMethod")
        .unwrap_or_else(|| panic!("missing KeepConcreteRemoteMethod in:\n{source}"));
    assert!(template_start < concrete_start, "{source}");
    let template_method = &source[template_start..concrete_start];
    let concrete_method = &source[concrete_start..];

    assert!(
        template_method.contains(&format!(
            "def apply(card: {template_card}, signal: _root_.golem.CancellationSignal = _root_.golem.CancellationSignal.never): _root_.scala.concurrent.Future[{template_card}]"
        )),
        "{template_method}"
    );
    assert!(template_method.contains(&format!("{template_card}.intoSchema.toValue(card)")));
    assert!(template_method.contains(&format!("{template_card}.fromSchema.fromValue(")));
    assert!(
        !template_method.contains(concrete_card),
        "{template_method}"
    );

    assert!(
        concrete_method.contains(&format!(
            "def apply(card: {concrete_card}, signal: _root_.golem.CancellationSignal = _root_.golem.CancellationSignal.never): _root_.scala.concurrent.Future[{concrete_card}]"
        )),
        "{concrete_method}"
    );
    assert!(concrete_method.contains(&format!("{concrete_card}.intoSchema.toValue(card)")));
    assert!(concrete_method.contains(&format!("{concrete_card}.fromSchema.fromValue(")));
    assert!(
        !concrete_method.contains(template_card),
        "{concrete_method}"
    );

    let list_start = source
        .find("final class KeepTemplateListRemoteMethod")
        .unwrap_or_else(|| panic!("missing KeepTemplateListRemoteMethod in:\n{source}"));
    let list_method = &source[list_start..template_start];
    assert!(
        list_method.contains(&format!("[{template_card}]")),
        "{list_method}"
    );
    assert!(list_method.contains(&format!("{template_card}.intoSchema.toValue(")));
    assert!(list_method.contains(&format!("{template_card}.fromSchema.fromValue(")));
    assert!(!list_method.contains(concrete_card), "{list_method}");

    compile_guest_if_enabled(dir.as_path());
}

/// Generates a bridge for an agent with rich named types (record, enum,
/// variant) and checks the emitted Scala definitions.
#[test]
fn generates_named_type_definitions() {
    let pkg = GeneratedPackage::new(multi_agent_wrapper_2_types()[0].clone());
    let dir = pkg.package_dir();
    let client = std::fs::read_to_string(
        dir.join("src/main/scala/golem/bridge/client/agent1/Agent1Client.scala"),
    )
    .unwrap();

    // enum Color -> sealed trait + case objects (cases extend the fully
    // qualified trait so a nested case can never shadow it).
    assert!(client.contains(
        "sealed trait Color extends _root_.scala.Product with _root_.scala.Serializable"
    ));
    assert!(client.contains("case object Red extends _root_.golem.bridge.client.agent1.Color"));
    assert!(client.contains("case object Green extends _root_.golem.bridge.client.agent1.Color"));
    assert!(client.contains("case object Blue extends _root_.golem.bridge.client.agent1.Color"));

    // record Person -> case class with mapped, fully qualified field types
    assert!(client.contains("final case class Person("));
    assert!(client.contains("firstName: _root_.scala.Predef.String"));
    assert!(client.contains("age: _root_.scala.Option[_root_.golem.bridge.runtime.UInt]"));
    assert!(client.contains("eyeColor: _root_.golem.bridge.client.agent1.Color"));

    // variant Location -> sealed trait + case classes / objects
    assert!(client.contains("sealed trait Location"));
    assert!(client.contains(
        "final case class Home(value: _root_.scala.Predef.String) extends _root_.golem.bridge.client.agent1.Location"
    ));
    assert!(
        client.contains("case object Unknown extends _root_.golem.bridge.client.agent1.Location")
    );
}

/// Each generated named composite type gets an `encode<Name>` / `decode<Name>`
/// codec in the `Codecs` object, structurally encoding to and decoding from the
/// runtime `SchemaValue`.
#[test]
fn generates_codecs_for_named_types() {
    let pkg = GeneratedPackage::new(multi_agent_wrapper_2_types()[0].clone());
    let client = std::fs::read_to_string(
        pkg.package_dir()
            .join("src/main/scala/golem/bridge/client/agent1/Agent1Client.scala"),
    )
    .unwrap();

    assert!(client.contains("object Codecs {"));

    // enum Color: positional case index encode / decode.
    assert!(client.contains(
        "def encodeColor(value: _root_.golem.bridge.client.agent1.Color): _root_.golem.bridge.runtime.SchemaValue"
    ));
    assert!(client.contains(
        "case _root_.golem.bridge.client.agent1.Color.Red => _root_.golem.bridge.runtime.SchemaValue.EnumValue(0)"
    ));
    assert!(client.contains(
        "def decodeColor(value: _root_.golem.bridge.runtime.SchemaValue): _root_.golem.bridge.client.agent1.Color"
    ));
    assert!(client.contains("_root_.golem.bridge.runtime.SchemaValueCodec.enumCase(value)"));

    // record Person: positional record fields, with the nested enum field
    // delegating to its fully qualified codec (so a local `Codecs` cannot shadow
    // it) and the optional u32 going through the runtime accessors. Encoding the
    // unsigned wrapper is routed through the range-validating runtime helper.
    assert!(client.contains("_root_.golem.bridge.runtime.SchemaValueCodec.recordFields(value)"));
    assert!(
        client.contains(
            "val f3 = _root_.golem.bridge.client.agent1.Codecs.encodeColor(value.eyeColor)"
        )
    );
    assert!(
        client.contains("val f3 = _root_.golem.bridge.client.agent1.Codecs.decodeColor(fields(3))")
    );
    assert!(client.contains("_root_.golem.bridge.runtime.SchemaValueCodec.encodeUInt(e0)"));
    assert!(client.contains("_root_.golem.bridge.runtime.SchemaValueCodec.asUInt(e0)"));

    // variant Location: case index + payload encode / decode.
    assert!(
        client.contains(
            "_root_.golem.bridge.runtime.SchemaValue.VariantValue(0, _root_.scala.Some(p))"
        )
    );
    assert!(client.contains("_root_.golem.bridge.runtime.SchemaValueCodec.variantCase(value)"));
    assert!(client.contains("_root_.golem.bridge.client.agent1.Location.Unknown"));
}

/// Fixed-list codecs validate the declared length on encode and decode, and
/// decode goes through the strict accessor that rejects an ordinary `list` node
/// (so a length-1 list can never be silently accepted as a fixed-list).
#[test]
fn fixed_list_codec_is_length_checked_and_strict() {
    // A record carrying a fixed-list field becomes a named composite, so its
    // codec is emitted in the `Codecs` object with the fixed-list logic inline.
    let pkg = GeneratedPackage::new(agent(
        "MatrixAgent",
        "scala",
        vec![field(
            "row",
            SchemaType::record(vec![named_field(
                "values",
                SchemaType::fixed_list(SchemaType::u32(), 3),
            )]),
        )],
        vec![method("noop", vec![], None)],
        vec![],
        AgentMode::Durable,
    ));
    let client = std::fs::read_to_string(
        pkg.package_dir()
            .join("src/main/scala/golem/bridge/client/matrix_agent/MatrixAgentClient.scala"),
    )
    .unwrap();

    // Encoding builds a fixed-list node and validates the declared length.
    assert!(client.contains("_root_.golem.bridge.runtime.SchemaValue.FixedListValue"));
    assert!(client.contains("Expected fixed-list of length 3"));
    // Decoding uses the strict accessor that only accepts a fixed-list node
    // (never an ordinary list) and re-checks the declared length.
    assert!(client.contains("_root_.golem.bridge.runtime.SchemaValueCodec.fixedListElements"));
}

/// The generated client object exposes the full surface: configuration
/// helpers, per-method `apply`/`trigger`/`scheduleAt` wrappers, a `Remote`
/// trait, and mode-aware constructors returning `Future[<Agent>Remote]`.
#[test]
fn generates_client_surface() {
    let pkg = GeneratedPackage::new(multi_agent_wrapper_2_types()[0].clone());
    let client = std::fs::read_to_string(
        pkg.package_dir()
            .join("src/main/scala/golem/bridge/client/agent1/Agent1Client.scala"),
    )
    .unwrap();

    // Configuration helpers delegate to the shared runtime cell.
    assert!(client.contains("object Agent1Client {"));
    assert!(client.contains(
        "def configure(server: _root_.golem.bridge.runtime.GolemServer, appName: _root_.scala.Predef.String, envName: _root_.scala.Predef.String, executionContext: _root_.scala.concurrent.ExecutionContext = _root_.scala.concurrent.ExecutionContext.global, reconnectWindow: _root_.scala.concurrent.duration.Duration = _root_.golem.bridge.runtime.Configuration.DefaultReconnectWindow)"
    ));
    assert!(client.contains(
        "def getConfiguration: _root_.golem.bridge.runtime.Configuration = _root_.golem.bridge.runtime.Configuration.get"
    ));

    // Per-method wrapper class with apply (await) / trigger / scheduleAt.
    assert!(client
        .contains("final class F1RemoteMethod private[Agent1Client] (resolved: _root_.golem.bridge.runtime.ResolvedAgent)"));
    assert!(client.contains(
        "def apply(): _root_.scala.concurrent.Future[_root_.golem.bridge.client.agent1.Location]"
    ));
    assert!(client.contains("methodParameters(), \"await\", _root_.scala.None"));
    assert!(client.contains("def trigger(): _root_.scala.concurrent.Future[_root_.scala.Unit]"));
    assert!(client.contains("methodParameters(), \"schedule\", _root_.scala.None).map(_ => ())"));
    assert!(client.contains(
        "def scheduleAt(when: _root_.java.time.Instant): _root_.scala.concurrent.Future[_root_.scala.Unit]"
    ));
    assert!(client.contains(
        "\"schedule\", _root_.scala.Some(_root_.golem.bridge.runtime.SchemaValueCodec.formatDatetime(when))"
    ));
    // The await result is decoded through the named-type codec.
    assert!(client.contains("_root_.golem.bridge.client.agent1.Codecs.decodeLocation(__value)"));

    // Remote trait + factory.
    assert!(client.contains("trait Agent1Remote {"));
    assert!(client.contains(
        "def agentId(): _root_.scala.concurrent.Future[_root_.golem.bridge.runtime.AgentId]"
    ));
    assert!(client.contains(
        "def agentId(): _root_.scala.concurrent.Future[_root_.golem.bridge.runtime.AgentId] = _root_.golem.bridge.runtime.Bridge.agentId(resolved)"
    ));
    assert!(client.contains("val f1: F1RemoteMethod"));
    assert!(client.contains(
        "private def bindRemote(resolved: _root_.golem.bridge.runtime.ResolvedAgent): Agent1Remote"
    ));

    // Durable agent: upsert returns the remote at once; create and getById reach the server.
    let params = "person: _root_.golem.bridge.client.agent1.Person, description: _root_.scala.Predef.String, photo: _root_.scala.collection.immutable.List[_root_.golem.bridge.runtime.UByte]";
    assert!(client.contains(&format!("def upsert({params}): Agent1Remote =")));
    assert!(client.contains(
        "bindRemote(_root_.golem.bridge.runtime.ResolvedAgent(_root_.golem.bridge.runtime.Configuration.get, agentTypeName, _root_.scala.Some(constructorParameters(person, description, photo)), _root_.scala.None))"
    ));
    assert!(client.contains(&format!(
        "def create({params}, keyed: _root_.scala.Boolean = false, env: _root_.scala.Predef.Map[_root_.scala.Predef.String, _root_.scala.Predef.String] = _root_.scala.Predef.Map.empty): _root_.scala.concurrent.Future[Agent1Remote]"
    )));
    assert!(client.contains(
        "_root_.golem.bridge.runtime.Bridge.createAgent(configuration, agentTypeName, parameters, keyed, agentConfig, env)"
    ));
    assert!(client.contains(
        "bindRemote(_root_.golem.bridge.runtime.ResolvedAgent(configuration, agentTypeName, _root_.scala.None, _root_.scala.Some(__response)))"
    ));
    assert!(client.contains(
        "def getById(agentId: _root_.golem.bridge.runtime.AgentId): _root_.scala.concurrent.Future[Agent1Remote]"
    ));
    assert!(client.contains(
        "_root_.golem.bridge.runtime.Bridge.getAgent(configuration, agentTypeName, agentId)"
    ));
    assert!(!client.contains("Phantom"));
    assert!(!client.contains("randomUUID()"));
    // Constructor parameters are packed through the named-type codec.
    assert!(client.contains("_root_.golem.bridge.client.agent1.Codecs.encodePerson(person)"));
}

/// An ephemeral agent exposes only `upsert`, a metadata-bearing proxy that does
/// not contact the server.
#[test]
fn ephemeral_agent_has_only_upsert() {
    let pkg = GeneratedPackage::new(agent(
        "EphemeralAgent",
        "scala",
        vec![field("name", SchemaType::string())],
        vec![method("ping", vec![], None)],
        vec![],
        AgentMode::Ephemeral,
    ));
    let client = std::fs::read_to_string(
        pkg.package_dir()
            .join("src/main/scala/golem/bridge/client/ephemeral_agent/EphemeralAgentClient.scala"),
    )
    .unwrap();

    assert!(
        client.contains("def upsert(name: _root_.scala.Predef.String): EphemeralAgentRemote ="),
        "ephemeral agent must expose upsert:\n{client}"
    );
    for absent in [
        "def create(",
        "def getById(",
        "def agentId",
        "Phantom",
        "randomUUID()",
        "Bridge.createAgent(",
    ] {
        assert!(!client.contains(absent), "unexpected {absent}:\n{client}");
    }
    assert!(
        client.contains("Future[_root_.golem.bridge.runtime.InvocationResult[_root_.scala.Unit]]")
    );
    assert!(client.contains("Future[_root_.golem.bridge.runtime.InvocationReceipt]"));

    compile(pkg.package_dir().as_path());
}

/// Generated codecs reject malformed wire shapes on the negative path: a
/// payload-less variant case carrying a payload, a unit-`result` arm carrying a
/// payload, and an invalid (surrogate) `char` on encode. (The runtime-only
/// strictness — option object shape, strict case-index
/// parsing — lives in the hand-written runtime sources, which the sbt
/// compile only type-checks rather than executes.)
#[test]
fn codecs_reject_malformed_wire_shapes() {
    let pkg = GeneratedPackage::new(agent(
        "GuardAgent",
        "scala",
        vec![field(
            "data",
            SchemaType::record(vec![
                named_field("initial", SchemaType::char()),
                named_field(
                    "status",
                    SchemaType::result(ResultSpec {
                        ok: None,
                        err: Some(Box::new(SchemaType::string())),
                    }),
                ),
                named_field(
                    "place",
                    SchemaType::variant(vec![
                        variant_case("here", Some(SchemaType::string())),
                        variant_case("nowhere", None),
                    ]),
                ),
            ]),
        )],
        vec![method("noop", vec![], None)],
        vec![],
        AgentMode::Durable,
    ));
    let client = std::fs::read_to_string(
        pkg.package_dir()
            .join("src/main/scala/golem/bridge/client/guard_agent/GuardAgentClient.scala"),
    )
    .unwrap();

    // char encode routes through the surrogate-rejecting runtime helper.
    assert!(client.contains("_root_.golem.bridge.runtime.SchemaValueCodec.encodeChar"));
    // unit-`result` ok arm rejects an unexpected payload.
    assert!(client.contains("Unexpected payload for unit result ok"));
    // payload-less variant case rejects an unexpected payload.
    assert!(client.contains("if (payload.nonEmpty) throw"));
    assert!(client.contains("Unexpected payload for payload-less variant case"));

    // The generated strictness paths (char encode, unit-result and variant
    // payload checks) must also compile.
    compile(pkg.package_dir().as_path());
}

/// The bridge for an agent with rich named types compiles with sbt.
#[test]
fn multi_agent_named_types_compiles() {
    let pkg = GeneratedPackage::new(multi_agent_wrapper_2_types()[0].clone());
    compile(pkg.package_dir().as_path());
}

/// Method names that are Scala keywords, and constructor/method parameters that
/// collide with reserved internal identifiers (helper defs, locals, inherited
/// trait members, the synthetic `when` parameter) or are Scala keywords, are
/// disambiguated so the generated client still compiles on both Scala versions.
#[test]
fn client_surface_handles_reserved_and_keyword_names() {
    let pkg = GeneratedPackage::new(agent(
        "HygieneAgent",
        // Same-language ("scala") so identifiers are only keyword-escaped, which
        // exercises the reserved-name disambiguation on its own.
        "scala",
        // Constructor parameters collide with internal constructor locals /
        // inherited members and include a keyword.
        vec![
            field("configuration", SchemaType::string()),
            field("agentTypeName", SchemaType::string()),
            field("keyed", SchemaType::string()),
            field("env", SchemaType::string()),
            field("type", SchemaType::string()),
        ],
        vec![
            // A keyword-named method whose parameters collide with method
            // internals (`when` synthetic param, `ec`/`resolved` locals, `f0`
            // record local) and include a keyword.
            method(
                "match",
                vec![
                    field("when", SchemaType::string()),
                    field("ec", SchemaType::string()),
                    field("resolved", SchemaType::string()),
                    field("f0", SchemaType::string()),
                    field("type", SchemaType::string()),
                ],
                None,
            ),
            // A method whose name collides with a universal `Any`/`AnyRef`
            // member, with parameters that collide with the structural
            // encoders' depth-0 temp-local names (`e0` for a list element, `p`
            // for a result payload, `t0` for a tuple value).
            method(
                "toString",
                vec![
                    field("e0", SchemaType::list(SchemaType::string())),
                    field("p", SchemaType::string()),
                    field("t0", SchemaType::string()),
                ],
                None,
            ),
            method("macro", vec![], None),
            method("forSome", vec![], None),
        ],
        vec![],
        AgentMode::Durable,
    ));
    let client = std::fs::read_to_string(
        pkg.package_dir()
            .join("src/main/scala/golem/bridge/client/hygiene_agent/HygieneAgentClient.scala"),
    )
    .unwrap();

    // Keyword method name yields a valid UpperCamel class name and a
    // backtick-escaped trait member.
    assert!(client.contains("final class MatchRemoteMethod private[HygieneAgentClient]"));
    assert!(client.contains("val `match`: MatchRemoteMethod"));

    // Method parameters colliding with internal names are renamed; the
    // synthetic `when` parameter of scheduleAt keeps its name.
    assert!(client.contains("when_2: _root_.scala.Predef.String"));
    assert!(client.contains("ec_2: _root_.scala.Predef.String"));
    assert!(client.contains("resolved_2: _root_.scala.Predef.String"));
    assert!(client.contains("f0_2: _root_.scala.Predef.String"));
    assert!(client.contains("when: _root_.java.time.Instant"));

    // Constructor parameters colliding with internal names are renamed too.
    assert!(client.contains("configuration_2: _root_.scala.Predef.String"));
    assert!(client.contains("agentTypeName_2: _root_.scala.Predef.String"));
    assert!(client.contains("keyed_2: _root_.scala.Predef.String"));
    assert!(client.contains("env_2: _root_.scala.Predef.String"));

    // Keyword parameters are backtick-escaped in both contexts.
    assert!(client.contains("`type`: _root_.scala.Predef.String"));

    // A method named like a universal member yields a valid class name and a
    // renamed trait member.
    assert!(client.contains("final class ToStringRemoteMethod private[HygieneAgentClient]"));
    assert!(client.contains("val toString_2: ToStringRemoteMethod"));

    // Parameters colliding with structural-encoder depth-0 temps are renamed.
    assert!(client.contains("e0_2: _root_.scala.collection.immutable.List"));
    assert!(client.contains("p_2: _root_.scala.Predef.String"));
    assert!(client.contains("t0_2: _root_.scala.Predef.String"));

    compile(pkg.package_dir().as_path());
}

/// Generated named-type members (record/flag fields, variant/enum/union cases)
/// whose names would clash with a synthesized case-class member or an inherited
/// `Product`/`Object`/`Any` member are disambiguated, while members that are
/// safe (e.g. `copy`) are left untouched, so the generated types compile on
/// both Scala versions.
#[test]
fn named_type_members_avoid_reserved_member_names() {
    let rec = def(
        "rec",
        SchemaType::record(vec![
            named_field("toString", SchemaType::string()),
            named_field("productPrefix", SchemaType::string()),
            // `productArity` clashes only because its inherited result type
            // (`Int`) differs from the field type, so it must be reserved for
            // arbitrary field types.
            named_field("productArity", SchemaType::string()),
            // `##` is a no-arg universal member; a backtick-escaped field of
            // that name must be renamed too.
            named_field("##", SchemaType::string()),
            // `copy` is a valid case-class field name (it suppresses the
            // synthesized copy), so it must NOT be renamed.
            named_field("copy", SchemaType::string()),
            named_field("data", SchemaType::string()),
        ]),
    );
    let choice = def(
        "choice",
        SchemaType::variant(vec![
            variant_case("toString", Some(SchemaType::string())),
            variant_case("other", None),
        ]),
    );
    let shade = def(
        "shade",
        SchemaType::r#enum(vec!["toString".into(), "other".into()]),
    );

    let pkg = GeneratedPackage::new(agent(
        "MembersAgent",
        // Same-language so member names keep their original casing and actually
        // collide with the reserved members.
        "scala",
        vec![field("rec", ref_to("rec"))],
        vec![method(
            "go",
            vec![
                field("choice", ref_to("choice")),
                field("shade", ref_to("shade")),
            ],
            None,
        )],
        vec![rec, choice, shade],
        AgentMode::Durable,
    ));
    let client = std::fs::read_to_string(
        pkg.package_dir()
            .join("src/main/scala/golem/bridge/client/members_agent/MembersAgentClient.scala"),
    )
    .unwrap();

    // Record fields colliding with case-class/Product/Object members are
    // renamed; a safe field name is preserved.
    assert!(client.contains("final case class Rec("));
    assert!(client.contains("toString_2: _root_.scala.Predef.String"));
    assert!(client.contains("productPrefix_2: _root_.scala.Predef.String"));
    assert!(client.contains("productArity_2: _root_.scala.Predef.String"));
    assert!(client.contains("`##_2`: _root_.scala.Predef.String"));
    assert!(client.contains("copy: _root_.scala.Predef.String"));
    assert!(client.contains("data: _root_.scala.Predef.String"));

    // Variant and enum case members colliding with inherited members are
    // renamed too (they become members of the companion object).
    assert!(client
        .contains("final case class toString_2(value: _root_.scala.Predef.String) extends _root_.golem.bridge.client.members_agent.Choice"));
    assert!(
        client.contains(
            "case object toString_2 extends _root_.golem.bridge.client.members_agent.Shade"
        )
    );

    compile(pkg.package_dir().as_path());
}

/// Identifier uniqueness is computed on the semantic Scala symbol (backticks
/// stripped), so a backtick-escaped name collides with the same plain reserved
/// name, and a plain/backticked pair among the inputs collide with each other.
#[test]
fn reserved_idents_collide_modulo_backticks() {
    assert_eq!(
        unique_idents_with_reserved(vec!["`ec`".to_string()], &["ec"]),
        vec!["`ec_2`".to_string()]
    );
    assert_eq!(
        unique_idents_with_reserved(vec!["foo".to_string(), "`foo`".to_string()], &[]),
        vec!["foo".to_string(), "`foo_2`".to_string()]
    );
}

// --- Scala identifier escaping -----------------------------------------------

#[test]
fn valid_scala_idents_are_recognized() {
    assert!(is_valid_scala_ident("foo"));
    assert!(is_valid_scala_ident("_foo"));
    assert!(is_valid_scala_ident("foo123"));
    assert!(is_valid_scala_ident("fooBar"));

    assert!(!is_valid_scala_ident(""));
    assert!(!is_valid_scala_ident("1foo"));
    assert!(!is_valid_scala_ident("foo-bar"));
    assert!(!is_valid_scala_ident("foo bar"));
}

#[test]
fn plain_idents_are_left_untouched() {
    assert_eq!(escape_scala_ident("foo"), "foo");
    assert_eq!(escape_scala_ident("fooBar"), "fooBar");
    assert_eq!(escape_scala_ident("_private"), "_private");
}

#[test]
fn keywords_are_backtick_escaped() {
    assert!(is_scala_keyword("type"));
    assert!(is_scala_keyword("match"));
    assert!(is_scala_keyword("enum"));
    assert!(is_scala_keyword("given"));
    // Scala 3 soft keywords are escaped defensively.
    assert!(is_scala_keyword("using"));
    assert!(is_scala_keyword("inline"));
    assert!(is_scala_keyword("forSome"));
    assert!(is_scala_keyword("macro"));
    assert!(!is_scala_keyword("foo"));

    assert_eq!(escape_scala_ident("type"), "`type`");
    assert_eq!(escape_scala_ident("match"), "`match`");
    assert_eq!(escape_scala_ident("enum"), "`enum`");
    assert_eq!(escape_scala_ident("using"), "`using`");
    assert_eq!(escape_scala_ident("forSome"), "`forSome`");
    assert_eq!(escape_scala_ident("macro"), "`macro`");
}

#[test]
fn illegal_characters_are_backtick_escaped() {
    assert_eq!(escape_scala_ident("foo-bar"), "`foo-bar`");
    assert_eq!(escape_scala_ident("1foo"), "`1foo`");
    assert_eq!(escape_scala_ident(""), "`_`");
}

#[test]
fn bare_underscore_is_not_a_plain_ident_and_is_escaped() {
    assert!(!is_valid_scala_ident("_"));
    assert_eq!(escape_scala_ident("_"), "`_`");
    // A double underscore is a legal plain identifier, though.
    assert!(is_valid_scala_ident("__"));
}

#[test]
fn backticks_in_input_cannot_break_out_of_escaping() {
    assert_eq!(escape_scala_ident("a`b`c"), "`abc`");
}

#[test]
fn term_ident_casing_respects_same_language() {
    // Cross-language: kebab-case WIT names become lowerCamelCase.
    assert_eq!(to_scala_term_ident("first-name", false), "firstName");
    // Same-language: already Scala-cased, only escaping is applied.
    assert_eq!(to_scala_term_ident("firstName", true), "firstName");
    assert_eq!(to_scala_term_ident("type", true), "`type`");
    assert_eq!(to_scala_term_ident("read-only", false), "readOnly");
}

// --- ScalaTypeName casing ----------------------------------------------------

#[test]
fn type_names_are_upper_camel_case() {
    let name = ScalaTypeName::from_owner_and_name(None::<&str>, "all-primitives", false);
    assert_eq!(name.to_string(), "AllPrimitives");

    let owned = ScalaTypeName::from_owner_and_name(Some("my-mod"), "the-type", false);
    assert_eq!(owned.to_string(), "MyModTheType");

    let segmented = ScalaTypeName::from_segments(["foo", "bar-baz"], false);
    assert_eq!(segmented.to_string(), "FooBarBaz");
}

/// A multimodal method input/output (`list<variant<… Role::Multimodal>>`) is
/// surfaced as a generated `sealed trait Multimodal<N>` with one case per
/// modality and a `List[Multimodal<N>]` parameter / return type, decoded
/// through the generated list codec. Structurally identical modality sets used
/// by multiple methods collapse to a single generated type, and the result
/// compiles.
#[test]
fn multimodal_input_and_output_compiles() {
    let parts = || {
        vec![
            variant_case("text", Some(SchemaType::string())),
            variant_case("image-url", Some(SchemaType::string())),
        ]
    };
    let agent_type = agent(
        "MediaAgent",
        // Non-same-language so modality case names normalize to UpperCamelCase.
        "",
        vec![field("name", SchemaType::string())],
        vec![
            // Multimodal input, scalar output.
            method(
                "describe",
                vec![field("content", multimodal(parts()))],
                Some(SchemaType::string()),
            ),
            // Scalar input, multimodal output reusing the same modality set.
            method(
                "render",
                vec![field("prompt", SchemaType::string())],
                Some(multimodal(parts())),
            ),
        ],
        vec![],
        AgentMode::Durable,
    );
    let pkg = GeneratedPackage::new(agent_type.clone());
    let client = std::fs::read_to_string(
        pkg.package_dir()
            .join("src/main/scala/golem/bridge/client/media_agent/MediaAgentClient.scala"),
    )
    .unwrap();

    // One sealed trait with a case per modality (UpperCamelCase, payload typed).
    assert!(client.contains(
        "sealed trait Multimodal0 extends _root_.scala.Product with _root_.scala.Serializable"
    ));
    assert!(client.contains("object Multimodal0 {"));
    assert!(client.contains(
        "final case class Text(value: _root_.scala.Predef.String) extends _root_.golem.bridge.client.media_agent.Multimodal0"
    ));
    assert!(client.contains(
        "final case class ImageUrl(value: _root_.scala.Predef.String) extends _root_.golem.bridge.client.media_agent.Multimodal0"
    ));

    // The structurally identical modality set used by both methods collapses to
    // a single generated type (no `Multimodal1`).
    assert!(
        !client.contains("Multimodal1"),
        "identical modality sets must collapse to one generated type"
    );

    // Input multimodal is surfaced as a single `List[Multimodal0]` parameter,
    // packed through the generated list codec.
    assert!(client.contains(
        "content: _root_.scala.collection.immutable.List[_root_.golem.bridge.client.media_agent.Multimodal0]"
    ));
    assert!(
        client.contains(
            "_root_.golem.bridge.client.media_agent.Codecs.encodeMultimodal0List(content)"
        )
    );

    // Output multimodal is decoded through the generated list codec.
    assert!(client.contains(
        "def apply(prompt: _root_.scala.Predef.String): _root_.scala.concurrent.Future[_root_.scala.collection.immutable.List[_root_.golem.bridge.client.media_agent.Multimodal0]]"
    ));
    assert!(
        client.contains(
            "_root_.golem.bridge.client.media_agent.Codecs.decodeMultimodal0List(__value)"
        )
    );

    // Element codecs encode each modality to a positional variant case.
    assert!(client.contains(
        "def encodeMultimodal0(value: _root_.golem.bridge.client.media_agent.Multimodal0): _root_.golem.bridge.runtime.SchemaValue"
    ));
    assert!(
        client.contains(
            "_root_.golem.bridge.runtime.SchemaValue.VariantValue(1, _root_.scala.Some(p))"
        )
    );

    compile(pkg.package_dir().as_path());

    let guest = GeneratedPackage::new_with_mode(agent_type, ScalaBridgeMode::GuestWasmRpc);
    let client = std::fs::read_to_string(
        guest
            .package_dir()
            .join("src/main/scala/golem/bridge/client/media_agent/MediaAgentClient.scala"),
    )
    .unwrap();
    assert!(client.contains("_root_.golem.runtime.rpc.SchemaRpcCodec.decodeValue(__tree)"));
    assert!(
        client.contains(
            "_root_.golem.bridge.client.media_agent.Codecs.decodeMultimodal0List(__value)"
        )
    );
    compile_guest_if_enabled(guest.package_dir().as_path());
}

/// A durable agent that declares local config overrides takes them in
/// `create` (mirroring the Scala SDK's RPC clients), one `Option[T] = None` per
/// declared override after `keyed`, and builds the `List[AgentConfigEntry]`
/// from the supplied values. The result compiles.
#[test]
fn local_config_overrides_compile() {
    let pkg = GeneratedPackage::new({
        let mut at = agent(
            "ConfigAgent",
            "scala",
            vec![field("name", SchemaType::string())],
            vec![method("ping", vec![], None)],
            vec![],
            AgentMode::Durable,
        );
        at.config = vec![
            local_config(vec!["db", "host"], SchemaType::string()),
            local_config(vec!["max-retries"], SchemaType::u32()),
        ];
        at
    });
    let client = std::fs::read_to_string(
        pkg.package_dir()
            .join("src/main/scala/golem/bridge/client/config_agent/ConfigAgentClient.scala"),
    )
    .unwrap();

    // Config override parameters: one `Option[T] = None` per declared override,
    // camelCased from the config path, between `keyed` and `env`.
    assert!(client.contains(
        "def create(name: _root_.scala.Predef.String, keyed: _root_.scala.Boolean = false, dbHost: _root_.scala.Option[_root_.scala.Predef.String] = _root_.scala.None, maxRetries: _root_.scala.Option[_root_.golem.bridge.runtime.UInt] = _root_.scala.None, env: _root_.scala.Predef.Map[_root_.scala.Predef.String, _root_.scala.Predef.String] = _root_.scala.Predef.Map.empty): _root_.scala.concurrent.Future[ConfigAgentRemote]"
    ));
    assert!(client.contains("def upsert(name: _root_.scala.Predef.String): ConfigAgentRemote ="));

    // Supplied overrides build `AgentConfigEntry` values keyed by the path.
    assert!(client.contains(
        "_root_.golem.bridge.runtime.AgentConfigEntry(_root_.scala.collection.immutable.List(\"db\", \"host\"), _root_.golem.bridge.runtime.PublicValueCodec"
    ));
    assert!(client.contains(
        "_root_.golem.bridge.runtime.AgentConfigEntry(_root_.scala.collection.immutable.List(\"max-retries\"), _root_.golem.bridge.runtime.PublicValueCodec"
    ));

    assert!(client.contains(
        "_root_.golem.bridge.runtime.Bridge.createAgent(configuration, agentTypeName, parameters, keyed, agentConfig, env).map"
    ));
    assert!(!client.contains("WithConfig"));

    compile(pkg.package_dir().as_path());
}

/// An ephemeral agent with local config overrides has no `create`, so it takes
/// no config overrides; and the `create` of a durable agent without config
/// declarations takes only `keyed` and `env` after its parameters.
#[test]
fn config_override_constructors_respect_mode_and_absence() {
    let ephemeral = GeneratedPackage::new({
        let mut at = agent(
            "EphemeralConfigAgent",
            "scala",
            vec![field("name", SchemaType::string())],
            vec![method("ping", vec![], None)],
            vec![],
            AgentMode::Ephemeral,
        );
        at.config = vec![local_config(vec!["db", "host"], SchemaType::string())];
        at
    });
    let ephemeral_client = std::fs::read_to_string(ephemeral.package_dir().join(
        "src/main/scala/golem/bridge/client/ephemeral_config_agent/EphemeralConfigAgentClient.scala",
    ))
    .unwrap();
    assert!(
        !ephemeral_client.contains("def create("),
        "ephemeral agent must not expose create:\n{ephemeral_client}"
    );
    assert!(!ephemeral_client.contains("dbHost"));
    assert!(!ephemeral_client.contains("AgentConfigEntry"));

    let no_config = GeneratedPackage::new(agent(
        "PlainAgent",
        "scala",
        vec![field("name", SchemaType::string())],
        vec![method("ping", vec![], None)],
        vec![],
        AgentMode::Durable,
    ));
    let no_config_client = std::fs::read_to_string(
        no_config
            .package_dir()
            .join("src/main/scala/golem/bridge/client/plain_agent/PlainAgentClient.scala"),
    )
    .unwrap();
    assert!(
        no_config_client.contains("def create(name: _root_.scala.Predef.String, keyed: _root_.scala.Boolean = false, env: _root_.scala.Predef.Map[_root_.scala.Predef.String, _root_.scala.Predef.String] = _root_.scala.Predef.Map.empty)"),
        "an agent without config declarations takes only keyed and env in create:\n{no_config_client}"
    );
    assert!(
        no_config_client.contains("val agentConfig = _root_.scala.collection.immutable.List()")
    );
}

/// Scala guest tool bridges emit a Scala.js guest-client project, a root client
/// with subtree accessors, canonical record construction, typed error enums,
/// and calls through the Scala SDK's `ToolClientRuntime` boundary.
#[test]
fn guest_tool_generation_emits_client_tree_and_runtime_boundary() {
    let pkg = GeneratedToolPackage::new(grep_tool());
    let dir = pkg.package_dir();
    let source = std::fs::read_to_string(
        dir.join("src/main/scala/golem/bridge/client/grep/GrepClient.scala"),
    )
    .unwrap();

    for shape in [
        "final class GrepClient",
        "object GrepClient",
        "def apply(): GrepClient",
        "def grep(",
        "def replace(",
        "sealed trait GrepError",
        "final case class BadPattern",
        "case object Io",
        "_root_.golem.runtime.tool.client.ToolRpcClient.transport(\"grep\")",
        "_root_.golem.schema.TypedSchemaValue(__schema, _root_.golem.schema.SchemaValue.RecordValue(__fields))",
        "_root_.golem.tool.ToolClientRuntime.invokeAndAwait[_root_.golem.bridge.client.grep.GrepError]",
        "_root_.golem.tool.ToolClientRuntime.start[_root_.scala.Nothing, _root_.scala.Unit]",
        "_root_.golem.tool.ToolInvocation[_root_.scala.Nothing, _root_.scala.Unit]",
        "object Codecs",
        "sealed trait ColorMode",
    ] {
        assert!(source.contains(shape), "missing {shape}:\n{source}");
    }

    assert!(
        !source.contains("golem.bridge.runtime"),
        "guest tool bridge must not reference the external REST runtime:\n{source}"
    );

    let build_sbt = std::fs::read_to_string(dir.join("build.sbt")).unwrap();
    assert!(build_sbt.contains("\"grep-tool-guest-client\""));
    assert!(build_sbt.contains("enablePlugins(ScalaJSPlugin)"));
    assert!(build_sbt.contains("scalaJSUseMainModuleInitializer := false"));
    assert!(dir.join("project/plugins.sbt").exists());

    compile_guest_if_enabled(dir.as_path());
}

/// Tool guest clients reserve Scala keywords, universal members, helper names,
/// and generated error names before emitting clients so awkward tool metadata
/// still produces valid, collision-free Scala.
#[test]
fn guest_tool_generation_handles_keywords_and_collisions() {
    let mut tool = grep_tool();
    tool.commands.nodes[0].name = "type".to_string();
    tool.commands.nodes[0].globals = Globals::default();
    tool.commands.nodes[0].subcommands = vec![];
    tool.commands.nodes[0].body = Some(CommandBody {
        positionals: Positionals {
            fixed: vec![
                positional("decode-result-value", SchemaType::string()),
                positional("elems0", SchemaType::fixed_list(SchemaType::string(), 1)),
            ],
            tail: None,
        },
        errors: vec![
            ErrorCase {
                name: "type".to_string(),
                doc: doc("type"),
                kind: ErrorKind::UsageError,
                exit_code: 2,
                payload: Some(SchemaType::string()),
            },
            ErrorCase {
                name: "type".to_string(),
                doc: doc("type duplicate"),
                kind: ErrorKind::RuntimeError,
                exit_code: 1,
                payload: None,
            },
        ],
        ..tool_body()
    });
    tool.commands.nodes.truncate(1);
    tool.schema = SchemaGraph::empty();

    let pkg = GeneratedToolPackage::new(tool);
    let dir = pkg.package_dir();
    let source = std::fs::read_to_string(
        dir.join("src/main/scala/golem/bridge/client/type_/TypeClient.scala"),
    )
    .unwrap();

    assert!(source.contains("package golem.bridge.client.type_"));
    assert!(source.contains("final class TypeClient"));
    assert!(source.contains("def `type`("));
    assert!(
        !source.contains("def type("),
        "keyword method name must not be emitted bare:\n{source}"
    );
    assert!(
        !source.contains("decodeResultValue: _root_.scala.Predef.String"),
        "parameter must not shadow the generated decodeResultValue helper:\n{source}"
    );
    assert!(source.contains("decodeResultValue_2: _root_.scala.Predef.String"));
    assert!(
        !source.contains("val elems0 = elems0.map"),
        "parameter must not shadow fixed-list encoder temporaries:\n{source}"
    );
    assert!(source.contains("elems0_2: _root_.scala.collection.immutable.List"));
    assert!(source.contains("val elems0 = elems0_2.map"));
    assert!(source.contains("final case class Type"));
    assert!(source.contains("case object Type_2"));
    assert!(source.contains("def decodeError(__error: _root_.golem.tool.NamedToolError)"));
    assert!(source.contains("if (__error.name == \"type\")"));
    assert!(source.contains("__error.payload.value"));
    assert!(source.contains("_root_.golem.tool.ToolErrorSupport.unmatchedPayload"));

    compile_guest_if_enabled(dir.as_path());
}

#[test]
fn guest_tool_error_decoder_distinguishes_cases_by_wire_name() {
    let mut tool = grep_tool();
    tool.commands.nodes[0].globals = Globals::default();
    tool.commands.nodes[0].subcommands = vec![];
    tool.commands.nodes[0].body = Some(CommandBody {
        errors: vec![
            ErrorCase {
                name: "first-payload".to_string(),
                doc: doc("first payload"),
                kind: ErrorKind::RuntimeError,
                exit_code: 1,
                payload: Some(SchemaType::string()),
            },
            ErrorCase {
                name: "second-payload".to_string(),
                doc: doc("second payload"),
                kind: ErrorKind::RuntimeError,
                exit_code: 2,
                payload: Some(SchemaType::string()),
            },
            ErrorCase {
                name: "first-unit".to_string(),
                doc: doc("first unit"),
                kind: ErrorKind::RuntimeError,
                exit_code: 3,
                payload: None,
            },
            ErrorCase {
                name: "second-unit".to_string(),
                doc: doc("second unit"),
                kind: ErrorKind::RuntimeError,
                exit_code: 4,
                payload: None,
            },
        ],
        ..tool_body()
    });
    tool.commands.nodes.truncate(1);
    tool.schema = SchemaGraph::empty();

    let pkg = GeneratedToolPackage::new(tool);
    let dir = pkg.package_dir();
    let source = std::fs::read_to_string(
        dir.join("src/main/scala/golem/bridge/client/grep/GrepClient.scala"),
    )
    .unwrap();

    for name in [
        "first-payload",
        "second-payload",
        "first-unit",
        "second-unit",
    ] {
        assert!(
            source.contains(&format!("if (__error.name == \"{name}\")")),
            "error case {name} must be selected by its wire name:\n{source}"
        );
    }
    assert_eq!(source.matches("__error.payload.value").count(), 4);
    assert!(source.contains("_root_.golem.tool.ToolErrorSupport.unmatchedPayload"));

    compile(dir.as_path());
}

#[test]
fn guest_tool_error_decoder_return_type_uses_error_trait_when_variant_shadows_name() {
    let mut tool = grep_tool();
    tool.commands.nodes[0].globals = Globals::default();
    tool.commands.nodes[0].subcommands = vec![];
    tool.commands.nodes[0].body = Some(CommandBody {
        errors: vec![
            ErrorCase {
                name: "grep-error".to_string(),
                doc: doc("grep error"),
                kind: ErrorKind::RuntimeError,
                exit_code: 1,
                payload: Some(SchemaType::string()),
            },
            ErrorCase {
                name: "io".to_string(),
                doc: doc("io"),
                kind: ErrorKind::RuntimeError,
                exit_code: 2,
                payload: None,
            },
        ],
        ..tool_body()
    });
    tool.commands.nodes.truncate(1);
    tool.schema = SchemaGraph::empty();

    let pkg = GeneratedToolPackage::new(tool);
    let dir = pkg.package_dir();
    let source = std::fs::read_to_string(
        dir.join("src/main/scala/golem/bridge/client/grep/GrepClient.scala"),
    )
    .unwrap();

    assert!(source.contains(
        "final case class GrepError(value: _root_.scala.Predef.String) extends _root_.golem.bridge.client.grep.GrepError"
    ));
    assert!(source.contains(
        "_root_.scala.Either[_root_.scala.Predef.String, _root_.golem.bridge.client.grep.GrepError]"
    ));
    assert!(source.contains("_root_.golem.bridge.client.grep.GrepError.GrepError"));
    assert!(source.contains("_root_.golem.bridge.client.grep.GrepError.Io"));

    compile(dir.as_path());
}

#[test]
fn guest_tool_error_trait_parents_do_not_resolve_to_generated_user_types() {
    let mut tool = grep_tool();
    let product_type = TypeId::from("product");
    tool.commands.nodes[0].globals = Globals::default();
    tool.commands.nodes[0].subcommands = vec![];
    tool.commands.nodes[0].body = Some(CommandBody {
        errors: vec![ErrorCase {
            name: "bad-product".to_string(),
            doc: doc("bad product"),
            kind: ErrorKind::RuntimeError,
            exit_code: 1,
            payload: Some(SchemaType::ref_to(product_type.clone())),
        }],
        ..tool_body()
    });
    tool.commands.nodes.truncate(1);
    tool.schema = SchemaGraph {
        defs: vec![SchemaTypeDef {
            id: product_type,
            name: Some("product".to_string()),
            body: SchemaType::record(vec![NamedFieldType {
                name: "name".to_string(),
                body: SchemaType::string(),
                metadata: MetadataEnvelope::default(),
            }]),
        }],
        root: SchemaType::record(vec![]),
    };

    let pkg = GeneratedToolPackage::new(tool);
    let dir = pkg.package_dir();

    compile(dir.as_path());
}

#[test]
fn tool_generation_result_decoding_compiles() {
    let mut tool = grep_tool();
    tool.commands.nodes[0].globals = Globals::default();
    tool.commands.nodes[0].subcommands = vec![];
    tool.commands.nodes[0].body = Some(CommandBody {
        positionals: Positionals {
            fixed: vec![positional("decode-result-value", SchemaType::string())],
            tail: None,
        },
        result: Some(ToolResultSpec {
            type_: SchemaType::string(),
            doc: doc("result"),
            formatters: vec![Formatter {
                name: "json".to_string(),
                doc: Doc::default(),
            }],
            default_formatter: "json".to_string(),
        }),
        ..tool_body()
    });
    tool.commands.nodes.truncate(1);
    tool.schema = SchemaGraph::empty();
    let pkg = GeneratedToolPackage::new(tool);
    let target_path = pkg.package_dir();
    let status = std::process::Command::new("sbt")
        .arg("--batch")
        .arg("compile")
        .current_dir(&target_path)
        .status()
        .expect("failed to run sbt; is it installed?");
    assert!(status.success(), "sbt compile failed in {target_path}");
}

#[test]
fn tool_generation_optional_stdout_compiles_as_started_invocation() {
    let mut tool = grep_tool();
    tool.commands.nodes[0].globals = Globals::default();
    tool.commands.nodes[0].subcommands = vec![];
    tool.commands.nodes[0].body = Some(CommandBody {
        stdout: Some(StreamSpec {
            doc: doc("optional stdout"),
            mime: vec![],
            required: false,
        }),
        result: Some(ToolResultSpec {
            type_: SchemaType::string(),
            doc: doc("result"),
            formatters: vec![],
            default_formatter: String::new(),
        }),
        errors: vec![ErrorCase {
            name: "failed".to_string(),
            doc: doc("failed"),
            kind: ErrorKind::RuntimeError,
            exit_code: 1,
            payload: Some(SchemaType::string()),
        }],
        ..tool_body()
    });
    tool.commands.nodes.truncate(1);
    tool.schema = SchemaGraph::empty();
    let pkg = GeneratedToolPackage::new(tool);
    let target_path = pkg.package_dir();
    let check_path = target_path
        .join("src/main/scala/golem/bridge/client/grep/OptionalStdoutCompileCheck.scala");
    std::fs::write(
        &check_path,
        r#"package golem.bridge.client.grep

object OptionalStdoutCompileCheck {
  private val rpc = new _root_.golem.tool.ToolRpcTransport {
def start(
  commandPath: _root_.scala.List[_root_.scala.Predef.String],
  input: _root_.golem.schema.TypedSchemaValue,
  stdin: _root_.scala.Option[_root_.golem.tool.ToolInputStream],
  stdout: _root_.scala.Boolean,
  stderr: _root_.scala.Boolean
): _root_.scala.Either[_root_.golem.tool.ToolRpcFailure, _root_.golem.tool.ToolRpcStarted] =
  _root_.scala.Left(_root_.golem.tool.ToolRpcFailure.Cancelled("cancelled"))
  }

  private val client = new GrepClient(rpc, _root_.scala.collection.immutable.List())
  val started: _root_.scala.Either[
  _root_.golem.tool.ToolError[GrepError],
  _root_.golem.tool.ToolInvocation[GrepError, _root_.scala.Predef.String]
  ] = client.grep()

  started.foreach { invocation =>
    val stdout: _root_.scala.Option[_root_.golem.tool.ToolInputStream] = invocation.stdout
    val result: _root_.scala.concurrent.Future[
      _root_.scala.Either[_root_.golem.tool.ToolError[GrepError], _root_.scala.Predef.String]
    ] = invocation.result
    invocation.cancel()
    val collected: _root_.scala.concurrent.Future[
      _root_.golem.tool.CollectedToolInvocation[GrepError, _root_.scala.Predef.String]
    ] = invocation.collect()(_root_.scala.concurrent.ExecutionContext.parasitic)
  }
}
"#,
    )
    .unwrap();

    let status = std::process::Command::new("sbt")
        .arg("--batch")
        .arg("compile")
        .current_dir(&target_path)
        .status()
        .expect("failed to run sbt; is it installed?");
    assert!(
        status.success(),
        "generated optional-stdout tool client did not compile in {target_path}"
    );
}

#[test]
fn tool_generation_infallible_error_type_uses_scala_nothing_when_user_type_is_named_nothing() {
    let mut tool = grep_tool();
    let nothing_type = TypeId::from("nothing");
    tool.commands.nodes[0].globals = Globals::default();
    tool.commands.nodes[0].subcommands = vec![];
    tool.commands.nodes[0].body = Some(CommandBody {
        positionals: Positionals {
            fixed: vec![positional(
                "value",
                SchemaType::ref_to(nothing_type.clone()),
            )],
            tail: None,
        },
        errors: vec![],
        ..tool_body()
    });
    tool.commands.nodes.truncate(1);
    tool.schema = SchemaGraph {
        defs: vec![SchemaTypeDef {
            id: nothing_type,
            name: Some("nothing".to_string()),
            body: SchemaType::record(vec![NamedFieldType {
                name: "value".to_string(),
                body: SchemaType::string(),
                metadata: MetadataEnvelope::default(),
            }]),
        }],
        root: SchemaType::record(vec![]),
    };
    let pkg = GeneratedToolPackage::new(tool);
    let target_path = pkg.package_dir();
    let source = std::fs::read_to_string(
        target_path.join("src/main/scala/golem/bridge/client/grep/GrepClient.scala"),
    )
    .unwrap();
    assert!(
        !source.contains("ToolError[Nothing]"),
        "generated tool client should use _root_.scala.Nothing:\n{source}"
    );
    assert!(source.contains("ToolError[_root_.scala.Nothing]"));

    let check_path =
        target_path.join("src/main/scala/golem/bridge/client/grep/NothingCompileCheck.scala");
    std::fs::write(
        &check_path,
        r#"package golem.bridge.client.grep

object NothingCompileCheck {
  private val rpc = new _root_.golem.tool.ToolRpcTransport {
def start(
  commandPath: _root_.scala.List[_root_.scala.Predef.String],
  input: _root_.golem.schema.TypedSchemaValue,
  stdin: _root_.scala.Option[_root_.golem.tool.ToolInputStream],
  stdout: _root_.scala.Boolean,
  stderr: _root_.scala.Boolean
): _root_.scala.Either[_root_.golem.tool.ToolRpcFailure, _root_.golem.tool.ToolRpcStarted] =
  _root_.scala.Right(
    _root_.golem.tool.ToolRpcStarted(
      _root_.scala.None,
      _root_.scala.None,
      _root_.scala.concurrent.Future.successful(
        _root_.scala.Right(_root_.golem.tool.ToolInvokeResult(_root_.scala.None))
      ),
      () => ()
    )
  )
  }

  private val client = new GrepClient(rpc, _root_.scala.collection.immutable.List())
  val result: _root_.scala.concurrent.Future[
_root_.scala.Either[
  _root_.golem.tool.ToolError[_root_.scala.Nothing],
  _root_.scala.Unit
]
  ] = client.grep(Nothing("x"))
}
"#,
    )
    .unwrap();

    let output = std::process::Command::new("sbt")
        .arg("--batch")
        .arg("compile")
        .current_dir(&target_path)
        .output()
        .expect("failed to run sbt; is it installed?");
    assert!(
        output.status.success(),
        "generated infallible tool client should use scala.Nothing, not a generated Nothing type, in {target_path}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn mcp_projections_compile_with_scala_generator() {
    let (typed, mixed) = super::mcp_import::projections();
    for (projected, typed) in [(typed, true), (mixed, false)] {
        let dir = TempDir::new().unwrap();
        let target = Utf8Path::from_path(dir.path()).unwrap();
        ScalaToolBridgeGenerator::new(projected.definition, target, true)
            .unwrap()
            .generate()
            .unwrap();
        let (name, client, fields) = if typed {
            (
                "typed",
                "TypedLookupClient",
                "val answer: String = result.structured.answer; val score: Long = result.structured.score",
            )
        } else {
            (
                "mixed",
                "MixedLookupClient",
                "val structured: Option[String] = result.structured",
            )
        };
        std::fs::write(
            target.join("src/main/scala/Consumer.scala"),
            format!(
                r#"
import golem.bridge.client.{name}_lookup.{client}
import scala.concurrent.ExecutionContext
object Consumer {{
  def consume(client: {client})(using ExecutionContext): Unit = {{
    client.{name}Lookup(Some(3L), "query", Map("region" -> "west"))
    client.{name}Lookup(None, "query", Map.empty).foreach {{ invocation =>
      val stdout: Option[golem.tool.ToolInputStream] = invocation.stdout
      invocation.result.foreach(_.foreach {{ result =>
        {fields}
        val content = result.content
        ()
      }})
    }}
  }}
}}
"#
            ),
        )
        .unwrap();
        compile(target);
    }
}

fn quantity_agent() -> AgentTypeSchema {
    let kilograms = SchemaType::quantity(QuantitySpec {
        base_unit: "kg".into(),
        allowed_suffixes: vec![],
        min: None,
        max: None,
    });
    let lengths = SchemaType::quantity(QuantitySpec {
        base_unit: "m".into(),
        allowed_suffixes: vec!["m".into(), "km".into()],
        min: None,
        max: None,
    });
    agent(
        "ScaleAgent",
        "rust",
        vec![field("name", SchemaType::string())],
        vec![
            method(
                "weigh",
                vec![field("load", kilograms.clone())],
                Some(kilograms),
            ),
            method("measure", vec![], Some(SchemaType::list(lengths.clone()))),
            method(
                "pace",
                vec![
                    field(
                        "interval",
                        SchemaType::quantity(QuantitySpec {
                            base_unit: "s".into(),
                            allowed_suffixes: vec!["ms".into(), "us".into()],
                            min: None,
                            max: None,
                        }),
                    ),
                    field(
                        "weight",
                        SchemaType::quantity(QuantitySpec {
                            base_unit: "g".into(),
                            allowed_suffixes: vec!["g".into()],
                            min: None,
                            max: None,
                        }),
                    ),
                ],
                None,
            ),
            method(
                "route",
                vec![field("leg", ref_to("leg"))],
                Some(ref_to("leg")),
            ),
        ],
        vec![def(
            "leg",
            SchemaType::record(vec![named_field("distance", lengths)]),
        )],
        AgentMode::Durable,
    )
}

/// A quantity is `Quantity[U]`, with one generated unit marker per distinct
/// unit; the runtime codec checks the unit on encode and decode.
#[test]
fn quantity_maps_to_unit_markers_in_external_mode() {
    let pkg = GeneratedPackage::new(quantity_agent());
    let package_dir = pkg.package_dir();
    let client = std::fs::read_to_string(
        package_dir.join("src/main/scala/golem/bridge/client/scale_agent/ScaleAgentClient.scala"),
    )
    .unwrap();

    assert!(client.contains(
        "_root_.golem.bridge.runtime.Quantity[_root_.golem.bridge.client.scale_agent.UnitKg]"
    ));
    assert!(client.contains("sealed trait UnitKg"));
    assert!(client.contains("sealed trait UnitM"));
    assert!(client.contains(
        "_root_.golem.bridge.runtime.Quantity.toSchemaValue[_root_.golem.bridge.client.scale_agent.UnitKg](load)"
    ));

    run_sbt_test(
        package_dir.as_path(),
        r#"
package golem.bridge.runtime

import golem.bridge.client.scale_agent.{Codecs, Leg, UnitKg, UnitM}

class StreamRuntimeTest extends munit.FunSuite {
  test("quantity round-trips through the runtime codec and the generated record codec") {
    val kg = Quantity[UnitKg](15, 1, "kg")
    assertEquals(Quantity.toSchemaValue(kg), SchemaValue.QuantityValue(15, 1, "kg"))
    assertEquals(Quantity.fromSchemaValue[UnitKg](Quantity.toSchemaValue(kg)), kg)
    val leg = Leg(Quantity[UnitM](2, 0, "km"))
    assertEquals(Codecs.decodeLeg(Codecs.encodeLeg(leg)), leg)
    val json = SchemaValueCodec.toJson(Codecs.encodeLeg(leg))
    assertEquals(SchemaValueCodec.fromJson(json).map(Codecs.decodeLeg), Right(leg))
  }
  test("quantity codec rejects units the schema does not allow") {
    intercept[BridgeException](Quantity.toSchemaValue(Quantity[UnitKg](1, 0, "lb")))
    intercept[BridgeException](Quantity.fromSchemaValue[UnitKg](SchemaValue.QuantityValue(1, 0, "g")))
    intercept[BridgeException](Quantity.fromSchemaValue[UnitM](SchemaValue.QuantityValue(1, 0, "cm")))
    intercept[BridgeException](Quantity.fromSchemaValue[UnitKg](SchemaValue.S64Value(1)))
    intercept[BridgeException](Codecs.encodeLeg(Leg(Quantity[UnitM](1, 0, "mi"))))
  }
}
"#,
    );
}

#[test]
fn quantity_maps_to_sdk_quantity_in_guest_mode() {
    let pkg = GeneratedPackage::new_with_mode(quantity_agent(), ScalaBridgeMode::GuestWasmRpc);
    let package_dir = pkg.package_dir();
    let client = std::fs::read_to_string(
        package_dir.join("src/main/scala/golem/bridge/client/scale_agent/ScaleAgentClient.scala"),
    )
    .unwrap();

    assert!(
        client.contains(
            "_root_.golem.schema.Quantity[_root_.golem.bridge.client.scale_agent.UnitKg]"
        )
    );
    assert!(client.contains(
        "@_root_.golem.runtime.annotations.quantityUnit(\"m\", \"km\") sealed trait UnitM"
    ));
    assert!(
        client
            .contains("@_root_.golem.runtime.annotations.quantityUnit(\"kg\") sealed trait UnitKg")
    );
    assert!(client.contains(
        "@_root_.golem.runtime.annotations.quantityUnit(\"s\", suffixes = _root_.scala.Seq(\"ms\", \"us\")) sealed trait UnitS"
    ));
    assert!(client.contains(
        "@_root_.golem.runtime.annotations.quantityUnit(\"g\", suffixes = _root_.scala.Seq(\"g\")) sealed trait UnitG"
    ));
    assert!(!client.contains("QuantityUnit["));
    assert!(client.contains(
        "_root_.golem.schema.Quantity.intoSchema[_root_.golem.bridge.client.scale_agent.UnitKg].toValue(load)"
    ));
    assert!(client.contains(
        "_root_.golem.schema.Quantity.fromSchema[_root_.golem.bridge.client.scale_agent.UnitKg].fromValue("
    ));
    assert!(!client.contains("golem.bridge.runtime"));
    compile_guest_if_enabled(package_dir.as_path());
}

/// Generated unit markers take names clear of user types.
#[test]
fn quantity_unit_markers_avoid_user_type_names() {
    let mut schema = quantity_agent();
    schema.schema.defs.push(def(
        "unit-kg",
        SchemaType::record(vec![named_field("value", SchemaType::s32())]),
    ));
    schema.methods.push(method(
        "describe",
        vec![field("value", ref_to("unit-kg"))],
        None,
    ));
    let pkg = GeneratedPackage::new(schema);
    let client = std::fs::read_to_string(
        pkg.package_dir()
            .join("src/main/scala/golem/bridge/client/scale_agent/ScaleAgentClient.scala"),
    )
    .unwrap();
    assert!(client.contains("sealed trait UnitKg"));
    assert!(!client.contains("final case class UnitKg("));
    compile(pkg.package_dir().as_path());
}

fn bare_binary_agent() -> AgentTypeSchema {
    let png = SchemaType::binary(BinaryRestrictions {
        mime_types: Some(vec!["image/png".into()]),
        ..Default::default()
    });
    let any = SchemaType::binary(BinaryRestrictions::default());
    agent(
        "ImageAgent",
        "scala",
        vec![],
        vec![
            method("thumbnail", vec![field("image", png.clone())], Some(png)),
            method(
                "chunks",
                vec![field("chunks", SchemaType::list(any.clone()))],
                Some(SchemaType::option(any)),
            ),
            method(
                "attach",
                vec![field(
                    "file",
                    golem_common::schema::unstructured::unstructured_binary_schema_type(
                        BinaryRestrictions {
                            mime_types: Some(vec!["application/pdf".into()]),
                            ..Default::default()
                        },
                    ),
                )],
                None,
            ),
        ],
        vec![],
        AgentMode::Durable,
    )
}

/// A bare `binary` uses the `Inline` case of the SDK's unstructured binary
/// type, typed by the schema's MIME allow-list. The guest bridge passes the
/// MIME type through unchecked in both directions, like a bare `text`'s
/// language: the executor checks the value against its schema.
#[test]
fn guest_bare_binary_uses_sdk_inline_binary_and_passes_mime_types_through() {
    let pkg = GeneratedPackage::new_with_mode(bare_binary_agent(), ScalaBridgeMode::GuestWasmRpc);
    let package_dir = pkg.package_dir();
    let client = std::fs::read_to_string(
        package_dir.join("src/main/scala/golem/bridge/client/image_agent/ImageAgentClient.scala"),
    )
    .unwrap();

    assert!(client.contains("image: _root_.golem.schema.UnstructuredBinary.Inline[\"image/png\"]"));
    assert!(client.contains(
        "chunks: _root_.scala.collection.immutable.List[_root_.golem.schema.UnstructuredBinary.Inline[_root_.scala.Predef.String]]"
    ));
    assert!(client.contains(
        "_root_.golem.schema.SchemaValue.BinaryValue(b0.data.toVector, b0.mimeType.map(_.toString))"
    ));
    assert!(client.contains("case _root_.golem.schema.SchemaValue.BinaryValue(bytes, mime0) => _root_.golem.schema.UnstructuredBinary.Inline[\"image/png\"](bytes.toArray, mime0.asInstanceOf[_root_.scala.Option[\"image/png\"]])"));
    assert!(!client.contains("__allowed"));
    assert!(!client.contains("is not allowed"));
    assert!(client.contains("file: _root_.golem.schema.UnstructuredBinary[\"application/pdf\"]"));
    assert!(client.contains(
        "_root_.golem.schema.UnstructuredBinary.intoSchema[\"application/pdf\"].toValue(file)"
    ));
    assert!(!client.contains("sealed trait UnstructuredBinary"));
    compile_guest_if_enabled(package_dir.as_path());
}

/// A quota token whose schema names a resource keeps the resource in the
/// SDK's `NamedQuotaToken` type parameter.
#[test]
fn guest_named_quota_token_keeps_its_resource_type() {
    let named = SchemaType::quota_token(QuotaTokenSpec {
        resource_name: Some("openai-tokens".into()),
    });
    let pkg = GeneratedPackage::new_with_mode(
        agent(
            "BudgetAgent",
            "scala",
            vec![],
            vec![
                method("grant", vec![field("token", named.clone())], Some(named)),
                method(
                    "any",
                    vec![field("token", SchemaType::quota_token(Default::default()))],
                    None,
                ),
            ],
            vec![],
            AgentMode::Durable,
        ),
        ScalaBridgeMode::GuestWasmRpc,
    );
    let package_dir = pkg.package_dir();
    let client = std::fs::read_to_string(
        package_dir.join("src/main/scala/golem/bridge/client/budget_agent/BudgetAgentClient.scala"),
    )
    .unwrap();

    assert!(
        client.contains("token: _root_.golem.host.QuotaApi.NamedQuotaToken[\"openai-tokens\"]")
    );
    assert!(
        client
            .contains("new _root_.golem.host.QuotaApi.NamedQuotaToken[\"openai-tokens\"](handle)")
    );
    assert!(client.contains("token: _root_.golem.host.QuotaApi.QuotaToken"));
    compile_guest_if_enabled(package_dir.as_path());
}

fn time_url_agent() -> AgentTypeSchema {
    let path = SchemaType::path(PathSpec {
        direction: PathDirection::InOut,
        kind: PathKind::Any,
        allowed_mime_types: None,
        allowed_extensions: None,
    });
    agent(
        "TimeUrlAgent",
        "scala",
        vec![field("start", SchemaType::datetime())],
        vec![
            method(
                "plan",
                vec![field("schedule", ref_to("schedule"))],
                Some(ref_to("schedule")),
            ),
            method(
                "wait",
                vec![
                    field("until", SchemaType::datetime()),
                    field("file", path.clone()),
                    field("link", SchemaType::url(UrlRestrictions::default())),
                ],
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
                named_field("next", SchemaType::option(SchemaType::datetime())),
            ]),
        )],
        AgentMode::Durable,
    )
}

fn assert_time_url_types(client: &str, path_type: &str) {
    for expected in [
        "at: _root_.java.time.Instant".to_string(),
        "every: _root_.java.time.Duration".to_string(),
        "link: _root_.java.net.URI".to_string(),
        format!("file: {path_type}"),
        "next: _root_.scala.Option[_root_.java.time.Instant]".to_string(),
        "until: _root_.java.time.Instant".to_string(),
        "_root_.scala.concurrent.Future[_root_.java.time.Duration]".to_string(),
        "when: _root_.java.time.Instant".to_string(),
    ] {
        assert!(client.contains(&expected), "missing {expected}:\n{client}");
    }
}

/// Datetime, duration, url and path map to `Instant`, `Duration`, `URI` and
/// the runtime `GolemPath`; datetime text is canonical UTC on output and any
/// RFC 3339 offset on input.
#[test]
fn external_datetime_duration_url_path_use_java_types() {
    let pkg = GeneratedPackage::new(time_url_agent());
    let package_dir = pkg.package_dir();
    let client = std::fs::read_to_string(
        package_dir
            .join("src/main/scala/golem/bridge/client/time_url_agent/TimeUrlAgentClient.scala"),
    )
    .unwrap();
    assert_time_url_types(&client, "_root_.golem.bridge.runtime.GolemPath");
    assert!(
        !package_dir
            .join("src/main/scala/golem/bridge/runtime/Datetime.scala")
            .exists()
    );

    run_sbt_test(
        package_dir.as_path(),
        r#"
package golem.bridge.runtime

import golem.bridge.client.time_url_agent.{Codecs, Schedule}
import java.time.{Duration, Instant}

class StreamRuntimeTest extends munit.FunSuite {
  private val schedule = Schedule(
    Instant.parse("2026-01-02T03:04:05.123456789Z"),
    Duration.ofNanos(-1500000001L),
    new java.net.URI("https://example.com/a?b=c"),
    GolemPath("/data/report.txt"),
    Some(Instant.EPOCH)
  )

  test("schedule round-trips through the generated codec and the JSON wire form") {
    val encoded = Codecs.encodeSchedule(schedule)
    assertEquals(
      SchemaValueCodec.recordFields(encoded),
      List(
        SchemaValue.DatetimeValue("2026-01-02T03:04:05.123456789Z"),
        SchemaValue.DurationValue(-1500000001L),
        SchemaValue.UrlValue("https://example.com/a?b=c"),
        SchemaValue.PathValue("/data/report.txt"),
        SchemaValue.OptionValue(Some(SchemaValue.DatetimeValue("1970-01-01T00:00:00Z")))
      )
    )
    assertEquals(Codecs.decodeSchedule(encoded), schedule)
    assertEquals(SchemaValueCodec.fromJson(SchemaValueCodec.toJson(encoded)).map(Codecs.decodeSchedule), Right(schedule))
  }

  test("datetime output is canonical UTC with up to nine fraction digits") {
    assertEquals(SchemaValueCodec.formatDatetime(Instant.parse("2026-01-01T00:00:00Z")), "2026-01-01T00:00:00Z")
    assertEquals(SchemaValueCodec.formatDatetime(Instant.parse("2026-01-01T00:00:00.120Z")), "2026-01-01T00:00:00.12Z")
    assertEquals(SchemaValueCodec.formatDatetime(Instant.parse("2026-01-01T00:00:00.000000001Z")), "2026-01-01T00:00:00.000000001Z")
    assertEquals(SchemaValueCodec.formatDatetime(Instant.parse("0000-01-01T00:00:00Z")), "0000-01-01T00:00:00Z")
    assertEquals(SchemaValueCodec.formatDatetime(Instant.parse("9999-12-31T23:59:59.999999999Z")), "9999-12-31T23:59:59.999999999Z")
  }

  test("datetime input accepts any RFC 3339 offset and converts it to UTC") {
    val utc = Instant.parse("2026-01-01T00:00:00.5Z")
    for (text <- List("2026-01-01T01:30:00.5+01:30", "2025-12-31T23:00:00.500-01:00", "2026-01-01t00:00:00.5z", "2026-01-01 00:00:00.5Z", "2026-01-01T00:00:00.5-00:00"))
      assertEquals(SchemaValueCodec.asDatetime(SchemaValue.DatetimeValue(text)), utc, text)
    assertEquals(Codecs.decodeSchedule(SchemaValue.RecordValue(SchemaValueCodec.recordFields(Codecs.encodeSchedule(schedule)).updated(0, SchemaValue.DatetimeValue("2026-01-02T05:04:05.123456789+02:00")))), schedule)
  }

  test("datetime outside the years 0000..9999 and malformed text are rejected") {
    for (instant <- List(Instant.parse("+10000-01-01T00:00:00Z"), Instant.parse("-0001-12-31T23:59:59.999999999Z"))) {
      val error = intercept[BridgeException](SchemaValueCodec.formatDatetime(instant))
      assert(error.getMessage.contains("outside the years 0000..9999"), error.getMessage)
      intercept[BridgeException](Codecs.encodeSchedule(schedule.copy(at = instant)))
    }
    for (text <- List("0000-01-01T00:00:00+00:01", "9999-12-31T23:59:59-00:01")) {
      val error = intercept[BridgeException](SchemaValueCodec.parseDatetime(text))
      assert(error.getMessage.contains("outside the years 0000..9999"), error.getMessage)
    }
    for (text <- List("2026-02-30T00:00:00Z", "2026-01-01T24:00:00Z", "2026-01-01T00:00:00", "2026-01-01T00:00:00.1234567891Z", "2026-01-01T00:00:00+24:00", "+12026-01-01T00:00:00Z"))
      intercept[BridgeException](SchemaValueCodec.parseDatetime(text))
  }

  test("duration beyond the s64 nanosecond range is an encode error") {
    val error = intercept[BridgeException](Codecs.encodeSchedule(schedule.copy(every = Duration.ofSeconds(Long.MaxValue))))
    assert(error.getMessage.contains("s64 nanoseconds"), error.getMessage)
    assertEquals(SchemaValueCodec.asDuration(SchemaValueCodec.encodeDuration(Duration.ofNanos(Long.MinValue))), Duration.ofNanos(Long.MinValue))
  }

  test("url text that is not a URI is a decode error") {
    val fields = SchemaValueCodec.recordFields(Codecs.encodeSchedule(schedule)).updated(2, SchemaValue.UrlValue("https://example.com/a b"))
    intercept[BridgeException](Codecs.decodeSchedule(SchemaValue.RecordValue(fields)))
  }
}
"#,
    );
}

#[test]
fn guest_datetime_duration_url_path_use_sdk_and_java_types() {
    let pkg = GeneratedPackage::new_with_mode(time_url_agent(), ScalaBridgeMode::GuestWasmRpc);
    let package_dir = pkg.package_dir();
    let client = std::fs::read_to_string(
        package_dir
            .join("src/main/scala/golem/bridge/client/time_url_agent/TimeUrlAgentClient.scala"),
    )
    .unwrap();
    assert_time_url_types(&client, "_root_.golem.schema.GolemPath");
    assert!(client.contains("_root_.golem.Datetime.fromInstant(when)"));
    assert!(client.contains("_root_.golem.runtime.rpc.SchemaRpcCodec.encodeDuration("));
    assert!(client.contains("_root_.golem.runtime.rpc.SchemaRpcCodec.asUrl("));
    assert!(!client.contains("golem.bridge.runtime"));
    compile_guest_if_enabled(package_dir.as_path());
}

fn plain_text() -> SchemaType {
    SchemaType::text(TextRestrictions::default())
}

fn localized_text() -> SchemaType {
    SchemaType::text(TextRestrictions {
        languages: Some(vec!["en".into(), "de".into()]),
        ..Default::default()
    })
}

fn refined_text() -> SchemaType {
    SchemaType::text(TextRestrictions {
        max_length: Some(16),
        regex: Some("^[a-z]+$".into()),
        ..Default::default()
    })
}

/// An agent using bare `text` (unrestricted, with a language allow-list, and
/// refined by length and regex) as a constructor parameter, a method
/// parameter, a result, a nested field and a stream element. A user type named
/// `text` also exists.
fn bare_text_agent() -> AgentTypeSchema {
    agent(
        "CaptionAgent",
        "scala",
        vec![field("greeting", plain_text())],
        vec![
            method(
                "caption",
                vec![field("body", plain_text()), field("slug", refined_text())],
                Some(localized_text()),
            ),
            method(
                "annotate",
                vec![field("note", ref_to("note"))],
                Some(ref_to("note")),
            ),
            method(
                "lines",
                vec![field("input", SchemaType::stream(Some(refined_text())))],
                Some(SchemaType::stream(Some(localized_text()))),
            ),
            method(
                "describe",
                vec![field("value", ref_to("text"))],
                Some(SchemaType::option(plain_text())),
            ),
        ],
        vec![
            def(
                "note",
                SchemaType::record(vec![
                    named_field("body", plain_text()),
                    named_field("title", SchemaType::option(refined_text())),
                    named_field("tags", SchemaType::list(localized_text())),
                ]),
            ),
            def(
                "text",
                SchemaType::record(vec![named_field("value", SchemaType::s32())]),
            ),
        ],
        AgentMode::Durable,
    )
}

/// A bare `text` is the runtime `Text` (text and optional language) in
/// external mode and goes through the native `TextValue` in both directions;
/// the restrictions stay with the server.
#[test]
fn external_bare_text_maps_to_runtime_text() {
    let pkg = GeneratedPackage::new(bare_text_agent());
    let package_dir = pkg.package_dir();
    let client = std::fs::read_to_string(
        package_dir
            .join("src/main/scala/golem/bridge/client/caption_agent/CaptionAgentClient.scala"),
    )
    .unwrap();

    for expected in [
        "greeting: _root_.golem.bridge.runtime.Text",
        "body: _root_.golem.bridge.runtime.Text",
        "slug: _root_.golem.bridge.runtime.Text",
        "title: _root_.scala.Option[_root_.golem.bridge.runtime.Text]",
        "tags: _root_.scala.collection.immutable.List[_root_.golem.bridge.runtime.Text]",
        "_root_.golem.bridge.runtime.AgentStream[_root_.golem.bridge.runtime.Text]",
        "_root_.golem.bridge.runtime.Text.toSchemaValue(slug)",
        "_root_.golem.bridge.runtime.Text.fromSchemaValue(",
    ] {
        assert!(client.contains(expected), "missing {expected}:\n{client}");
    }
    assert!(!client.contains("final case class Text("));
    assert!(!client.contains("Bare text"));

    let graph = SchemaGraph {
        defs: vec![],
        root: localized_text(),
    };
    let graph_json = serde_json::to_string(&serde_json::to_string(&graph).unwrap()).unwrap();
    run_sbt_test(
        package_dir.as_path(),
        &r#"
package golem.bridge.runtime

import golem.bridge.client.caption_agent.{Codecs, Note}

class StreamRuntimeTest extends munit.FunSuite {
  test("bare text round-trips through the runtime codec and the generated record codec") {
    assertEquals(Text.toSchemaValue(Text("hello")), SchemaValue.TextValue("hello", None))
    assertEquals(Text.toSchemaValue(Text("hallo", Some("de"))), SchemaValue.TextValue("hallo", Some("de")))
    assertEquals(Text.fromSchemaValue(SchemaValue.TextValue("hello", Some("en"))), Text("hello", Some("en")))
    intercept[BridgeException](Text.fromSchemaValue(SchemaValue.StringValue("hello")))
    val note = Note(Text("body"), Some(Text("slug")), List(Text("hi", Some("en")), Text("hallo", Some("de"))))
    assertEquals(
      Codecs.encodeNote(note),
      SchemaValue.RecordValue(
        List(
          SchemaValue.TextValue("body", None),
          SchemaValue.OptionValue(Some(SchemaValue.TextValue("slug", None))),
          SchemaValue.ListValue(List(SchemaValue.TextValue("hi", Some("en")), SchemaValue.TextValue("hallo", Some("de"))))
        )
      )
    )
    assertEquals(Codecs.decodeNote(Codecs.encodeNote(note)), note)
    val json = SchemaValueCodec.toJson(Codecs.encodeNote(note))
    assertEquals(SchemaValueCodec.fromJson(json).map(Codecs.decodeNote), Right(note))
  }
  test("the public value codec carries bare text with and without a language") {
    val codec = PublicValueCodec.fromSchemaGraphJson(__GRAPH__)
    for (value <- List(SchemaValue.TextValue("hello", None), SchemaValue.TextValue("hallo", Some("de")))) {
      assertEquals(codec.decode(codec.encode(value)), value)
    }
  }
}
"#
        .replace("__GRAPH__", &graph_json),
    );
}

/// A bare `text` is the SDK's `golem.schema.Text` in guest mode, encoded and
/// decoded through its schema instances.
#[test]
fn guest_bare_text_uses_sdk_text() {
    let pkg = GeneratedPackage::new_with_mode(bare_text_agent(), ScalaBridgeMode::GuestWasmRpc);
    let package_dir = pkg.package_dir();
    let client = std::fs::read_to_string(
        package_dir
            .join("src/main/scala/golem/bridge/client/caption_agent/CaptionAgentClient.scala"),
    )
    .unwrap();

    for expected in [
        "greeting: _root_.golem.schema.Text",
        "body: _root_.golem.schema.Text",
        "slug: _root_.golem.schema.Text",
        "title: _root_.scala.Option[_root_.golem.schema.Text]",
        "tags: _root_.scala.collection.immutable.List[_root_.golem.schema.Text]",
        "_root_.golem.schema.AgentStream[_root_.golem.schema.Text]",
        "_root_.golem.schema.Text.intoSchema.toValue(slug)",
        "_root_.golem.schema.Text.fromSchema.fromValue(",
    ] {
        assert!(client.contains(expected), "missing {expected}:\n{client}");
    }
    assert!(!client.contains("golem.bridge.runtime"));
    compile_guest_if_enabled(package_dir.as_path());
}
