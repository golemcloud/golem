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
use crate::bridge_gen::scala::grep_tool;
use crate::bridge_gen::type_naming::test_type_naming;
use camino::{Utf8Path, Utf8PathBuf};
use golem_cli::bridge_gen::typescript::tool::TypeScriptToolBridgeGenerator;
use golem_cli::bridge_gen::typescript::{
    TypeScriptBridgeGenerator, TypeScriptBridgeMode, TypeScriptTypeName,
};
use golem_cli::bridge_gen::{
    BridgeGenerator, BridgeMode, bridge_client_directory_name, tool_bridge_client_directory_name,
};
use golem_cli::model::language::GuestLanguage;
use golem_common::model::agent::{AgentMode, CorsOptions, HttpMountDetails};
use golem_common::schema::schema_type::{
    BinaryRestrictions, DiscriminatorRule, PathDirection, PathKind, PathSpec, PermissionCardSpec,
    QuantitySpec, ResultSpec, TextRestrictions, UnionBranch, UnionSpec, UrlRestrictions,
};
use golem_common::schema::schema_type::{NumericBound, NumericRestrictions};
use golem_common::schema::tool::{StreamSpec, Tool};
use golem_common::schema::unstructured::{
    unstructured_binary_schema_type, unstructured_text_schema_type,
};
use golem_common::schema::{AgentTypeSchema, MetadataEnvelope, SchemaType};
use golem_schema::http::FileMapping;
use tempfile::TempDir;
use test_r::{test, test_dep};

struct GeneratedPackage {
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

    pub fn target_dir(&self) -> &Utf8Path {
        Utf8Path::from_path(self.dir.path()).unwrap()
    }
}

#[test_dep(scope = PerWorker, tagged_as = "single_agent_wrapper_types_1")]
fn ts_single_agent_wrapper_1() -> GeneratedPackage {
    GeneratedPackage::new(single_agent_wrapper_types()[0].clone())
}

#[test_dep(scope = PerWorker, tagged_as = "multi_agent_wrapper_2_types_1")]
fn ts_multi_agent_wrapper_2_types_1() -> GeneratedPackage {
    GeneratedPackage::new(multi_agent_wrapper_2_types()[0].clone())
}

#[test_dep(scope = PerWorker, tagged_as = "multi_agent_wrapper_2_types_2")]
fn ts_multi_agent_wrapper_2_types_2() -> GeneratedPackage {
    GeneratedPackage::new(multi_agent_wrapper_2_types()[1].clone())
}

#[test_dep(scope = PerWorker, tagged_as = "counter_agent")]
fn ts_counter_agent() -> GeneratedPackage {
    GeneratedPackage::new(agent(
        "CounterAgent",
        "typescript",
        vec![field("name", SchemaType::string())],
        vec![method("increment", vec![], Some(SchemaType::f64()))],
        vec![],
        AgentMode::Durable,
    ))
}

#[test_dep(scope = PerWorker, tagged_as = "ts_code_first_snippets_foo_agent")]
fn ts_code_first_snippets_foo_agent() -> GeneratedPackage {
    GeneratedPackage::new(code_first_snippets_agent_type(
        GuestLanguage::TypeScript,
        "FooAgent",
    ))
}

fn compile_guest_durable_agent() {
    let mut agent_type = agent(
        "GuestAgent",
        "typescript",
        vec![
            field("name", SchemaType::string()),
            field("labels", SchemaType::list(SchemaType::string())),
            field("nickname", SchemaType::option(SchemaType::string())),
            field(
                "properties",
                SchemaType::map(SchemaType::string(), SchemaType::u32()),
            ),
            field("created-at", SchemaType::datetime()),
            field("large-count", SchemaType::u64()),
        ],
        vec![
            method("read", vec![], Some(SchemaType::u64())),
            method("createdAt", vec![], Some(SchemaType::datetime())),
            method("reset", vec![], None),
        ],
        vec![],
        AgentMode::Durable,
    );
    agent_type.config = vec![local_config(vec!["limits", "maximum"], SchemaType::u64())];
    let dir = TempDir::new().unwrap();
    let target_dir = Utf8Path::from_path(dir.path()).unwrap();
    std::fs::remove_dir_all(target_dir).ok();
    let package_dir = target_dir.join("guest-agent-guest-client");
    let mut generator = TypeScriptBridgeGenerator::new_with_mode(
        agent_type,
        &package_dir,
        true,
        TypeScriptBridgeMode::GuestWasmRpc,
    )
    .unwrap();
    generator.generate().unwrap();
    std::fs::write(
        package_dir.join("bigint-fixture.ts"),
        r#"import { GuestAgent } from './guest-agent-guest-client';
const client = await GuestAgent.upsert('example', ['label'], undefined, new Map(), { seconds: 1767225600n, nanoseconds: 0 }, 18446744073709551615n);
const output: Promise<bigint> = client.read();
const id = client.agentId();
async function created(): Promise<void> {
  const keyed: GuestAgent = await GuestAgent.create('example', [], undefined, new Map(), { seconds: 0n, nanoseconds: 0 }, 1n, { keyed: true, config: { limits: { maximum: 5n } }, env: { MODE: 'test' } });
  const fresh: GuestAgent = await GuestAgent.create('example', [], undefined, new Map(), { seconds: 0n, nanoseconds: 0 }, 1n);
  const found: GuestAgent = await GuestAgent.getById(await keyed.agentId());
  // @ts-expect-error config values are typed by the config path
  await GuestAgent.create('example', [], undefined, new Map(), { seconds: 0n, nanoseconds: 0 }, 1n, { config: { limits: { maximum: 'x' } } });
  void [fresh, found];
}
void [output, id, created];
"#,
    )
    .unwrap();
    include_in_tsconfig(&package_dir, "bigint-fixture.ts");
    install_and_build(&package_dir);
}

fn include_in_tsconfig(package_dir: &Utf8Path, file: &str) {
    let path = package_dir.join("tsconfig.json");
    let mut tsconfig: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    tsconfig["include"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::Value::String(file.to_string()));
    std::fs::write(&path, serde_json::to_string_pretty(&tsconfig).unwrap()).unwrap();
}

#[test]
fn single_agent_wrapper_1_compiles(
    #[tagged_as("single_agent_wrapper_types_1")] _pkg: &GeneratedPackage,
) {
}

#[test]
fn multi_agent_wrapper_2_types_1_compiles(
    #[tagged_as("multi_agent_wrapper_2_types_1")] _pkg: &GeneratedPackage,
) {
}

#[test]
fn multi_agent_wrapper_2_types_2_compiles(
    #[tagged_as("multi_agent_wrapper_2_types_2")] _pkg: &GeneratedPackage,
) {
}

#[test]
fn counter_agent_compiles(#[tagged_as("counter_agent")] _pkg: &GeneratedPackage) {}

#[test]
fn code_first_snippets_ts_foo_agent_compiles(
    #[tagged_as("ts_code_first_snippets_foo_agent")] _pkg: &GeneratedPackage,
) {
}

#[test]
fn guest_durable_agent_compiles() {
    compile_guest_durable_agent();
}

#[test]
fn guest_native_streams_compile() {
    let dir = TempDir::new().unwrap();
    let package_dir = Utf8Path::from_path(dir.path())
        .unwrap()
        .join("guest-streaming-agent-guest-client");
    let mut generator = TypeScriptBridgeGenerator::new_with_mode(
        crate::bridge_gen::fixtures::guest_streaming_agent_type("typescript"),
        &package_dir,
        true,
        TypeScriptBridgeMode::GuestWasmRpc,
    )
    .unwrap();
    generator.generate().unwrap();
    let source =
        std::fs::read_to_string(package_dir.join("guest-streaming-agent-guest-client.ts")).unwrap();
    assert!(source.contains("base.agentStreamToHandle"));
    assert!(source.contains("base.agentStreamFromHandle"));
    assert!(source.contains("satisfies base.SchemaCodec"));
    assert!(source.contains("get graph()"));
    assert!(source.contains("toValue: (item: any): base.SchemaValue => base.withCapabilityAdoptionTransaction((): base.SchemaValue =>"));
    assert!(!source.contains("createStreamingRemoteMethod"));
    std::fs::write(
        package_dir.join("usage.ts"),
        r#"
import { guest as base } from '@golemcloud/golem-ts-sdk';
import { GuestStreamingAgent } from './guest-streaming-agent-guest-client';
async function exercise() {
  const client = await GuestStreamingAgent.upsert('native');
  const items = base.AgentStream.from([{ label: 'root', children: [] }]);
  const nested = await client.nested(base.AgentStream.from([items]));
  await client.nested(nested); // unread direct forwarding
  const bundle = await client.exchange('label', await client.produce());
  await client.forward(bundle);
  await client.recursive({ tag: 'branch', val: [{ tag: 'leaf', val: await client.produce() }] });
  for await (const item of await client.produce()) { const label: string = item.label; void label; }
  await client.consume.abortable(new AbortController().signal, base.AgentStream.from(['x']));
  const status = await client.status.trigger();
  void status.id;
  // @ts-expect-error native streams only support awaited RPC
  client.consume.trigger(base.AgentStream.from(['x']));
  // @ts-expect-error native stream outputs cannot be scheduled
  client.produce.schedule({ seconds: 0n, nanoseconds: 0 });
  // @ts-expect-error recursive stream methods cannot be scheduled
  client.recursive.schedule({ seconds: 0n, nanoseconds: 0 }, { tag: 'branch', val: [] });
}
void exercise;
"#,
    )
    .unwrap();
    install_and_build(&package_dir);
}

#[test]
fn guest_trailing_optional_parameters_and_sdk_results_compile() {
    let result = |ok: SchemaType, err: SchemaType| {
        SchemaType::result(ResultSpec {
            ok: Some(Box::new(ok)),
            err: Some(Box::new(err)),
        })
    };
    let agent_type = agent(
        "OptionalAgent",
        "typescript",
        vec![
            field("name", SchemaType::string()),
            field("nickname", SchemaType::option(SchemaType::string())),
            field("tag", SchemaType::option(SchemaType::u32())),
        ],
        vec![
            method(
                "lookup",
                vec![
                    field("first", SchemaType::option(SchemaType::string())),
                    field("count", SchemaType::u32()),
                    field("last", SchemaType::option(SchemaType::string())),
                ],
                Some(result(SchemaType::u64(), SchemaType::string())),
            ),
            method(
                "accept",
                vec![field(
                    "outcome",
                    result(SchemaType::string(), SchemaType::u32()),
                )],
                Some(SchemaType::option(SchemaType::string())),
            ),
        ],
        vec![],
        AgentMode::Durable,
    );
    let dir = TempDir::new().unwrap();
    let package_dir = Utf8Path::from_path(dir.path())
        .unwrap()
        .join("optional-agent-guest-client");
    TypeScriptBridgeGenerator::new_with_mode(
        agent_type,
        &package_dir,
        true,
        TypeScriptBridgeMode::GuestWasmRpc,
    )
    .unwrap()
    .generate()
    .unwrap();
    let source =
        std::fs::read_to_string(package_dir.join("optional-agent-guest-client.ts")).unwrap();
    assert!(source.contains("nickname?: string"), "{source}");
    assert!(
        source.contains("[first: string | undefined, count: number, last?: string]"),
        "{source}"
    );
    assert!(source.contains("base.Result<bigint, string>"), "{source}");
    assert!(source.contains("base.Result.ok("), "{source}");
    assert!(!source.contains("'ok' in v"), "{source}");
    std::fs::write(
        package_dir.join("usage.ts"),
        r#"
import { bridge as base } from '@golemcloud/golem-ts-sdk';
import { OptionalAgent } from './optional-agent-guest-client';
async function exercise() {
  const client = await OptionalAgent.upsert('name');
  await OptionalAgent.upsert('name', 'nick');
  await OptionalAgent.upsert('name', undefined, 3);
  const found: base.Result<bigint, string> = await client.lookup(undefined, 1);
  if (found.tag === 'ok') { const value: bigint = found.val; void value; }
  const isOk: boolean = found.isOk();
  void isOk;
  await client.lookup('first', 1, 'last');
  client.lookup.trigger(undefined, 1);
  client.lookup.schedule({ seconds: 0n, nanoseconds: 0 }, undefined, 1);
  // @ts-expect-error an optional parameter before a required one cannot be omitted
  await client.lookup(1);
  const accepted: string | undefined = await client.accept(base.Result.ok('yes'));
  await client.accept(base.Result.err(1));
  void accepted;
}
void exercise;
"#,
    )
    .unwrap();
    install_and_build(&package_dir);
}

#[test]
fn guest_named_nested_and_unit_results_compile() {
    let agent_type = agent(
        "OutcomeAgent",
        "typescript",
        vec![field("name", SchemaType::string())],
        vec![
            method(
                "named",
                vec![field("outcome", ref_to("outcome"))],
                Some(ref_to("outcome")),
            ),
            method(
                "nested",
                vec![],
                Some(SchemaType::option(ref_to("wrapped"))),
            ),
            method(
                "unit-ok",
                vec![field("note", ref_to("maybe-note"))],
                Some(SchemaType::result(ResultSpec {
                    ok: None,
                    err: Some(Box::new(SchemaType::string())),
                })),
            ),
        ],
        vec![
            def(
                "outcome",
                SchemaType::result(ResultSpec {
                    ok: Some(Box::new(SchemaType::u32())),
                    err: Some(Box::new(SchemaType::string())),
                }),
            ),
            def(
                "wrapped",
                SchemaType::variant(vec![
                    variant_case("done", Some(ref_to("outcome"))),
                    variant_case("pending", None),
                ]),
            ),
            def("maybe-note", SchemaType::option(SchemaType::string())),
        ],
        AgentMode::Durable,
    );
    let dir = TempDir::new().unwrap();
    let package_dir = Utf8Path::from_path(dir.path())
        .unwrap()
        .join("outcome-agent-guest-client");
    TypeScriptBridgeGenerator::new_with_mode(
        agent_type,
        &package_dir,
        true,
        TypeScriptBridgeMode::GuestWasmRpc,
    )
    .unwrap()
    .generate()
    .unwrap();
    let source =
        std::fs::read_to_string(package_dir.join("outcome-agent-guest-client.ts")).unwrap();
    assert!(source.contains("base.Result<number, string>"), "{source}");
    assert!(source.contains("base.Result<void, string>"), "{source}");
    assert!(source.contains("note?: MaybeNote"), "{source}");
    std::fs::write(
        package_dir.join("usage.ts"),
        r#"
import { bridge as base } from '@golemcloud/golem-ts-sdk';
import { OutcomeAgent } from './outcome-agent-guest-client';
async function exercise() {
  const client = await OutcomeAgent.upsert('name');
  const named: base.Result<number, string> = await client.named(base.Result.ok(1));
  const nested = await client.nested();
  if (nested !== undefined && nested.tag === 'done') {
    const inner: base.Result<number, string> = nested.val;
    void inner;
  }
  const unit: base.Result<void, string> = await client.unitOk();
  await client.unitOk('note');
  void named; void unit;
}
void exercise;
"#,
    )
    .unwrap();
    install_and_build(&package_dir);
}

#[test]
fn native_json_clients_compile_in_both_modes() {
    for mode in [
        TypeScriptBridgeMode::ExternalRest,
        TypeScriptBridgeMode::GuestWasmRpc,
    ] {
        let dir = TempDir::new().unwrap();
        generate_and_compile_with_mode(
            crate::bridge_gen::fixtures::json_agent("typescript"),
            Utf8Path::from_path(dir.path()).unwrap(),
            mode,
        );
        if mode == TypeScriptBridgeMode::GuestWasmRpc {
            let package = Utf8Path::from_path(dir.path())
                .unwrap()
                .join("json-agent-guest-client");
            let client = package.join("json-agent-guest-client.js");
            let source = std::fs::read_to_string(&client).unwrap();
            std::fs::write(
                &client,
                source.replace("@golemcloud/golem-ts-sdk", "./guest-runtime.mjs"),
            )
            .unwrap();
            let json_runtime = std::fs::canonicalize(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../sdks/ts/packages/golem-ts-sdk/dist/runtime/internal/schema-model/json.mjs"
            ))
            .unwrap();
            std::fs::write(
                package.join("guest-runtime.mjs"),
                format!(
                    r#"import {{ assertJsonValue, parseJsonValue, stringifyJsonValue }} from {};
let response;
export function setResponse(value) {{ response = value; }}
export const bridge = {{
  assertJsonValue, parseJsonValue, stringifyJsonValue,
  withCapabilityAdoptionTransaction: (body) => body(),
  decodeOwnedResult: (result, decode) => decode(result),
  upsertRemoteAgent: () => ({{
    invokeAndAwait: async (_method, input) => response ?? input.fields[0],
  }}),
}};
"#,
                    serde_json::to_string(&json_runtime).unwrap(),
                ),
            )
            .unwrap();
            run_node_script(
                &package,
                "json-round-trip.mjs",
                r#"import assert from 'node:assert/strict';
import { JsonAgent } from './json-agent-guest-client.js';
import { setResponse } from './guest-runtime.mjs';
const client = await JsonAgent.upsert({ initial: true });
for (const value of [{ b: [1, null, { x: 'y' }], a: 1.5 }, [null, false], null, 'text', 3.5, true]) {
  assert.deepEqual(await client.echo(value), value);
  const nested = { payload: value, maybe: value, items: [value] };
  assert.deepEqual(await client.nested(nested), nested);
}
for (const response of [{ tag: 'string', value: '{}' }, { tag: 'json', value: '{' }]) {
  setResponse(response);
  await assert.rejects(client.echo(null));
}
"#,
            );
        }
    }
}

#[test]
fn guest_clients_release_the_streams_of_a_refused_result_once() {
    let dir = TempDir::new().unwrap();
    let dir = Utf8Path::from_path(dir.path()).unwrap();
    generate_and_compile_with_mode(
        agent(
            "RefusedAgent",
            "typescript",
            vec![],
            vec![
                method(
                    "items",
                    vec![],
                    Some(SchemaType::record(vec![
                        named_field("items", SchemaType::stream(Some(SchemaType::string()))),
                        named_field("details", SchemaType::json()),
                    ])),
                ),
                method("clear", vec![], None),
            ],
            vec![],
            AgentMode::Durable,
        ),
        dir,
        TypeScriptBridgeMode::GuestWasmRpc,
    );
    let package = dir.join("refused-agent-guest-client");
    let client = package.join("refused-agent-guest-client.js");
    let source = std::fs::read_to_string(&client).unwrap();
    std::fs::write(
        &client,
        source.replace("@golemcloud/golem-ts-sdk", "./guest-runtime.mjs"),
    )
    .unwrap();
    let stream_scope = std::fs::canonicalize(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../sdks/ts/packages/golem-ts-sdk/dist/runtime/internal/schema-model/streamScope.mjs"
    ))
    .unwrap();
    std::fs::write(
        package.join("guest-runtime.mjs"),
        format!(
            r#"import {{ ownSchemaValueStreams, withNativeStreamScope }} from {};
export let closes = 0;
const response = () => ({{ tag: 'record', fields: [
  {{ tag: 'stream', handle: {{ close: () => {{ closes += 1; }} }} }},
  {{ tag: 'string', value: 'not JSON' }},
] }});
export const bridge = {{
  ownSchemaValueStreams, withNativeStreamScope,
  withCapabilityAdoptionTransaction: (body) => body(),
  throwIfAborted: () => {{}},
  v: {{ record: (fields) => ({{ tag: 'record', fields }}) }},
  agentStreamFromHandle: (handle) => handle,
  parseJsonValue: JSON.parse,
  decodeOwnedResult: async (result, decode) => {{
    try {{ return await decode(result); }}
    catch (error) {{ result.fields[0].handle.close(); throw error; }}
  }},
  upsertRemoteAgent: () => ({{ invokeAndAwait: async () => response() }}),
}};
"#,
            serde_json::to_string(&stream_scope).unwrap(),
        ),
    )
    .unwrap();
    run_node_script(
        &package,
        "refused-results.mjs",
        r#"import assert from 'node:assert/strict';
import { RefusedAgent } from './refused-agent-guest-client.js';
import * as runtime from './guest-runtime.mjs';
const client = await RefusedAgent.upsert();
await assert.rejects(client.items(), /Expected a JSON schema value/);
assert.equal(runtime.closes, 1);
await assert.rejects(client.clear(), /unexpected result value/);
assert.equal(runtime.closes, 2);
"#,
    );
}

fn uuid_agent() -> AgentTypeSchema {
    agent(
        "UuidAgent",
        "typescript",
        vec![field("id", SchemaType::uuid())],
        vec![
            method(
                "echo",
                vec![field("value", SchemaType::uuid())],
                Some(SchemaType::uuid()),
            ),
            method(
                "nested",
                vec![field("value", ref_to("uuid-holder"))],
                Some(ref_to("uuid-holder")),
            ),
        ],
        vec![def(
            "uuid-holder",
            SchemaType::record(vec![
                named_field("id", SchemaType::uuid()),
                named_field("maybe", SchemaType::option(SchemaType::uuid())),
                named_field("ids", SchemaType::list(SchemaType::uuid())),
            ]),
        )],
        AgentMode::Durable,
    )
}

#[test]
fn guest_uuid_values_use_sdk_uuid_and_compile() {
    let dir = TempDir::new().unwrap();
    let package_dir = Utf8Path::from_path(dir.path())
        .unwrap()
        .join("uuid-agent-guest-client");
    TypeScriptBridgeGenerator::new_with_mode(
        uuid_agent(),
        &package_dir,
        true,
        TypeScriptBridgeMode::GuestWasmRpc,
    )
    .unwrap()
    .generate()
    .unwrap();
    let source = std::fs::read_to_string(package_dir.join("uuid-agent-guest-client.ts")).unwrap();
    assert!(source.contains("base.Uuid.from(n.value)"), "{source}");
    assert!(!source.contains("base.Uuid.parse("), "{source}");
    std::fs::write(
        package_dir.join("usage.ts"),
        r#"
import { bridge as base } from '@golemcloud/golem-ts-sdk';
import { UuidAgent } from './uuid-agent-guest-client';
async function exercise() {
  const id: base.Uuid = base.Uuid.parse('dd00721b-3329-4621-a01d-c71f02cd78c6');
  const client = await UuidAgent.upsert(id);
  const echoed: base.Uuid = await client.echo(id);
  const nested = await client.nested({ id, maybe: undefined, ids: [id] });
  const nestedId: base.Uuid = nested.id;
  const maybe: base.Uuid | undefined = nested.maybe;
  const ids: base.Uuid[] = nested.ids;
  void echoed; void nestedId; void maybe; void ids;
}
void exercise;
"#,
    )
    .unwrap();
    install_and_build(&package_dir);
}

#[test]
fn external_uuid_values_use_bridge_uuid_and_compile() {
    let dir = TempDir::new().unwrap();
    let target_dir = Utf8Path::from_path(dir.path()).unwrap();
    generate_and_compile(uuid_agent(), target_dir);
    let source = std::fs::read_to_string(
        generated_package_dir(target_dir, "uuid-agent").join("uuid-agent-client.ts"),
    )
    .unwrap();
    assert!(
        source.contains("base.Uuid.parse(n.value as string)"),
        "{source}"
    );
    assert!(!source.contains("base.Uuid.from("), "{source}");
    assert!(source.contains("kind: 'uuid', value: ("), "{source}");
    assert!(source.contains("value: base.Uuid"), "{source}");
}

#[test]
fn guest_agent_generated_names_do_not_collide_with_schema_names() {
    let dir = TempDir::new().unwrap();
    generate_and_compile_with_mode(
        agent(
            "CollisionAgent",
            "typescript",
            vec![
                field("resolved", SchemaType::string()),
                field("options", SchemaType::string()),
            ],
            vec![
                method("resolved", vec![], Some(SchemaType::string())),
                method("agentId", vec![], Some(SchemaType::string())),
            ],
            vec![],
            AgentMode::Durable,
        ),
        Utf8Path::from_path(dir.path()).unwrap(),
        TypeScriptBridgeMode::GuestWasmRpc,
    );
}

#[test]
fn static_and_instance_agent_methods_can_share_names() {
    let methods = vec![
        method("upsert", vec![], Some(SchemaType::string())),
        method("create", vec![], Some(SchemaType::string())),
        method("getById", vec![], Some(SchemaType::string())),
        method("getConfiguration", vec![], Some(SchemaType::string())),
    ];

    for (mode, suffix) in [
        (TypeScriptBridgeMode::ExternalRest, "client"),
        (TypeScriptBridgeMode::GuestWasmRpc, "guest-client"),
    ] {
        let dir = TempDir::new().unwrap();
        let target = Utf8Path::from_path(dir.path()).unwrap();
        let package_dir = target.join(format!("collision-agent-{suffix}"));
        TypeScriptBridgeGenerator::new_with_mode(
            agent(
                "CollisionAgent",
                "typescript",
                vec![],
                methods.clone(),
                vec![],
                AgentMode::Durable,
            ),
            &package_dir,
            true,
            mode,
        )
        .unwrap()
        .generate()
        .unwrap();

        let source =
            std::fs::read_to_string(package_dir.join(format!("collision-agent-{suffix}.ts")))
                .unwrap();
        for method_name in ["upsert", "create", "getById", "getConfiguration"] {
            assert!(
                source.contains(&format!("  readonly {method_name}:")),
                "missing instance method {method_name} in {mode:?}\n{source}"
            );
        }
        install_and_build(&package_dir);
    }
}

#[test]
fn external_rest_config_uses_application_json_for_named_non_streaming_values() {
    let dir = TempDir::new().unwrap();
    let target = Utf8Path::from_path(dir.path()).unwrap();
    let mut agent_type = agent(
        "ConfigAgent",
        "typescript",
        vec![],
        vec![],
        vec![def(
            "config-shape",
            SchemaType::record(vec![
                named_field("maybe-region", SchemaType::option(SchemaType::string())),
                named_field(
                    "outcome",
                    SchemaType::result(ResultSpec {
                        ok: Some(Box::new(SchemaType::string())),
                        err: None,
                    }),
                ),
                named_field(
                    "mode",
                    SchemaType::variant(vec![
                        variant_case("off", None),
                        variant_case("on", Some(SchemaType::string())),
                    ]),
                ),
                named_field(
                    "target",
                    SchemaType::union(UnionSpec {
                        branches: vec![UnionBranch {
                            tag: "command".to_string(),
                            body: SchemaType::string(),
                            discriminator: DiscriminatorRule::Prefix {
                                prefix: "cmd:".to_string(),
                            },
                            metadata: MetadataEnvelope::default(),
                        }],
                    }),
                ),
                named_field(
                    "document",
                    unstructured_text_schema_type(TextRestrictions::default()),
                ),
                named_field(
                    "attachment",
                    unstructured_binary_schema_type(BinaryRestrictions::default()),
                ),
            ]),
        )],
        AgentMode::Durable,
    );
    agent_type.config = vec![local_config(
        vec!["limits", "maximum"],
        ref_to("config-shape"),
    )];
    let package_dir = target.join("config-agent-client");
    TypeScriptBridgeGenerator::new_with_mode(
        agent_type,
        &package_dir,
        true,
        TypeScriptBridgeMode::ExternalRest,
    )
    .unwrap()
    .generate()
    .unwrap();

    let source = std::fs::read_to_string(package_dir.join("config-agent-client.ts")).unwrap();
    assert!(source.contains("function encodeConfigShape(value: ConfigShape): base.SchemaValue"));
    assert!(source.contains(".application(encodeConfigShape(configLimitsMaximum))"));
    assert!(source.contains("value: configValue"));
    assert!(source.contains("kind: 'result'"));
    assert!(source.contains("Unknown variant case"));
    assert!(source.contains("Unknown union branch"));
    assert!(source.contains("base.UnstructuredText.toSchemaValue"));
    assert!(source.contains("base.UnstructuredBinary.toSchemaValue"));
    install_and_build(&package_dir);
}

#[test]
fn guest_agent_runtime_import_alias_does_not_collide_with_agent_class() {
    let dir = TempDir::new().unwrap();
    generate_and_compile_with_mode(
        agent(
            "GuestUnstructuredText",
            "typescript",
            vec![],
            vec![],
            vec![],
            AgentMode::Durable,
        ),
        Utf8Path::from_path(dir.path()).unwrap(),
        TypeScriptBridgeMode::GuestWasmRpc,
    );
}

#[test]
fn guest_schema_graph_registry_does_not_collide_with_agent_class() {
    let dir = TempDir::new().unwrap();
    let target = Utf8Path::from_path(dir.path()).unwrap();
    let mut agent_type = agent(
        "__golemSchemaGraphs",
        "typescript",
        vec![],
        vec![],
        vec![],
        AgentMode::Durable,
    );
    agent_type.config = vec![local_config(vec!["region"], SchemaType::string())];
    let source_name = format!(
        "{}.ts",
        bridge_client_directory_name(&agent_type.type_name, BridgeMode::Guest)
    );
    let mut generator = TypeScriptBridgeGenerator::new_with_mode(
        agent_type,
        target,
        true,
        TypeScriptBridgeMode::GuestWasmRpc,
    )
    .unwrap();
    generator.generate().unwrap();

    let source = std::fs::read_to_string(target.join(source_name)).unwrap();
    assert!(source.contains("export class __golemSchemaGraphs"));
    assert!(source.contains("const __golemSchemaGraphs1 = {"));
    assert!(source.contains("graph: __golemSchemaGraphs1.graph0()"));
    install_and_build(target);
}

#[test]
fn guest_agent_class_name_does_not_collide_with_reachable_schema_type() {
    let dir = TempDir::new().unwrap();
    generate_and_compile_with_mode(
        agent(
            "Payload",
            "typescript",
            vec![field("value", ref_to("payload"))],
            vec![],
            vec![def(
                "payload",
                SchemaType::record(vec![crate::bridge_gen::fixtures::named_field(
                    "text",
                    SchemaType::string(),
                )]),
            )],
            AgentMode::Durable,
        ),
        Utf8Path::from_path(dir.path()).unwrap(),
        TypeScriptBridgeMode::GuestWasmRpc,
    );
}

#[test]
fn guest_agent_constructor_fields_that_normalize_alike_remain_distinct() {
    let dir = TempDir::new().unwrap();
    generate_and_compile_with_mode(
        agent(
            "ProjectedConstructor",
            "typescript",
            vec![
                field("a-b", SchemaType::string()),
                field("a_b", SchemaType::string()),
                field("record", ref_to("normalized-record")),
                field("flags", ref_to("normalized-flags")),
            ],
            vec![
                method("do-work", vec![], None),
                method("do_work", vec![], None),
            ],
            vec![
                def(
                    "normalized-record",
                    SchemaType::record(vec![
                        crate::bridge_gen::fixtures::named_field("a-b", SchemaType::string()),
                        crate::bridge_gen::fixtures::named_field("a_b", SchemaType::string()),
                    ]),
                ),
                def(
                    "normalized-flags",
                    SchemaType::flags(vec!["a-b".into(), "a_b".into()]),
                ),
            ],
            AgentMode::Durable,
        ),
        Utf8Path::from_path(dir.path()).unwrap(),
        TypeScriptBridgeMode::GuestWasmRpc,
    );
}

#[test]
fn guest_inputs_do_not_shadow_runtime_class_or_codec_bindings() {
    let dir = TempDir::new().unwrap();
    generate_and_compile_with_mode(
        agent(
            "BindingCollisionAgent",
            "typescript",
            vec![
                field("base", SchemaType::string()),
                field("BindingCollisionAgent", SchemaType::string()),
                field("encodePayload", ref_to("payload")),
                field("decodePayload", ref_to("payload")),
            ],
            vec![method(
                "run",
                vec![
                    field("base", SchemaType::string()),
                    field("BindingCollisionAgent", SchemaType::string()),
                    field("encodePayload", ref_to("payload")),
                    field("decodePayload", ref_to("payload")),
                ],
                None,
            )],
            vec![def(
                "payload",
                SchemaType::record(vec![crate::bridge_gen::fixtures::named_field(
                    "value",
                    SchemaType::string(),
                )]),
            )],
            AgentMode::Durable,
        ),
        Utf8Path::from_path(dir.path()).unwrap(),
        TypeScriptBridgeMode::GuestWasmRpc,
    );
}

#[test]
fn external_constructor_and_test_helpers_allocate_all_colliding_names() {
    let mut agent_type = agent(
        "ExternalCollisionAgent",
        "typescript",
        vec![
            field("base", SchemaType::string()),
            field("ExternalCollisionAgent", SchemaType::string()),
            field("encodePayload", ref_to("payload")),
            field("parameters", SchemaType::string()),
            field("options", SchemaType::string()),
            field("keyed", SchemaType::string()),
            field("agentConfig", SchemaType::string()),
            field("configFooBar", SchemaType::string()),
        ],
        vec![
            method(
                "do-work",
                vec![
                    field("base", SchemaType::string()),
                    field("__json", SchemaType::string()),
                    field("__result", SchemaType::string()),
                ],
                None,
            ),
            method(
                "do_work",
                vec![field("encodePayload", ref_to("payload"))],
                None,
            ),
        ],
        vec![def(
            "payload",
            SchemaType::record(vec![crate::bridge_gen::fixtures::named_field(
                "value",
                SchemaType::string(),
            )]),
        )],
        AgentMode::Durable,
    );
    agent_type.config = vec![
        local_config(vec!["foo-bar"], SchemaType::string()),
        local_config(vec!["foo_bar"], SchemaType::string()),
    ];
    let dir = TempDir::new().unwrap();
    generate_and_compile(agent_type, Utf8Path::from_path(dir.path()).unwrap());
}

#[test]
fn ephemeral_agent_is_a_local_metadata_bearing_proxy() {
    let mut agent_type = agent(
        "EphemeralAgent",
        "typescript",
        vec![field("name", SchemaType::string())],
        vec![method("run", vec![], Some(SchemaType::string()))],
        vec![],
        AgentMode::Ephemeral,
    );
    agent_type.config = vec![local_config(vec!["model"], SchemaType::string())];

    let pkg = GeneratedPackage::new(agent_type);
    let package_dir = generated_package_dir(pkg.target_dir(), "ephemeral-agent");
    let client = std::fs::read_to_string(package_dir.join("ephemeral-agent-client.ts")).unwrap();

    assert!(client.contains("static upsert("));
    assert!(!client.contains("static async create("));
    assert!(!client.contains("static async getById("));
    assert!(!client.contains("agentId("));
    assert!(!client.contains("base.createAgent("));
    assert!(!client.contains("agentConfig"));
    assert!(client.contains("parameters: this.parameters,"));
    assert!(client.contains("base.createEphemeralRemoteMethod"));
}

#[test]
fn ephemeral_agent_method_can_be_named_agent_config() {
    let pkg = GeneratedPackage::new(agent(
        "EphemeralAgentConfig",
        "typescript",
        vec![],
        vec![method("agentConfig", vec![], Some(SchemaType::string()))],
        vec![],
        AgentMode::Ephemeral,
    ));
    let package_dir = generated_package_dir(pkg.target_dir(), "ephemeral-agent-config");
    let client =
        std::fs::read_to_string(package_dir.join("ephemeral-agent-config-client.ts")).unwrap();
    assert!(client.contains("agentConfig: base.EphemeralRemoteMethod"));
    assert!(!client.contains("agentConfig1: base.EphemeralRemoteMethod"));
}

#[test]
fn bridge_tests_schema_value_encoding(
    #[tagged_as("ts_code_first_snippets_foo_agent")] pkg: &GeneratedPackage,
) {
    let package_dir = generated_package_dir(pkg.target_dir(), "foo-agent");
    let index_ts = std::fs::read_to_string(package_dir.join("foo-agent-client.ts")).unwrap();
    assert!(index_ts.contains("kind"));
    assert!(index_ts.contains("SchemaValue"));
}

#[test]
fn guest_durable_generation_uses_sdk_runtime_surface() {
    let dir = TempDir::new().unwrap();
    let target = Utf8Path::from_path(dir.path()).unwrap();
    let mut agent_type = agent(
        "GuestAgent",
        "typescript",
        vec![
            field("name", SchemaType::string()),
            field("labels", SchemaType::list(SchemaType::string())),
            field("nickname", SchemaType::option(SchemaType::string())),
            field(
                "properties",
                SchemaType::map(SchemaType::string(), SchemaType::u32()),
            ),
            field("created-at", SchemaType::datetime()),
            field("large-count", SchemaType::u64()),
        ],
        vec![
            method("read", vec![], Some(SchemaType::u64())),
            method("createdAt", vec![], Some(SchemaType::datetime())),
            method("reset", vec![], None),
        ],
        vec![
            def(
                "reachable-config",
                SchemaType::U64 {
                    restrictions: Some(NumericRestrictions {
                        min: Some(NumericBound::Unsigned(1)),
                        max: Some(NumericBound::Unsigned(u64::MAX)),
                        unit: Some("requests".to_string()),
                    }),
                    metadata: MetadataEnvelope::default(),
                },
            ),
            def("unreachable-config", SchemaType::string()),
        ],
        AgentMode::Durable,
    );
    agent_type.config = vec![local_config(
        vec!["limits", "maximum"],
        ref_to("reachable-config"),
    )];
    let mut generator = TypeScriptBridgeGenerator::new_with_mode(
        agent_type,
        target,
        true,
        TypeScriptBridgeMode::GuestWasmRpc,
    )
    .unwrap();
    generator.generate().unwrap();

    let source = std::fs::read_to_string(target.join("guest-agent-guest-client.ts")).unwrap();
    let package = std::fs::read_to_string(target.join("package.json")).unwrap();
    assert!(source.contains("import { bridge as base } from '@golemcloud/golem-ts-sdk'"));
    assert!(package.contains("\"name\": \"guest-agent-guest-client\""));
    assert!(package.contains("@golemcloud/golem-ts-sdk"));
    assert!(!package.contains("@golemcloud/golem-ts-bridge"));
    assert!(!source.contains("configure("));
    assert!(!source.contains("base.createAgent"));
    assert!(source.contains("static async upsert("));
    assert!(source.contains("static async create("));
    assert!(source.contains("static async getById("));
    assert!(source.contains(
        "return new GuestAgent(await base.getRemoteAgentById(\"GuestAgent\", agentId));"
    ));
    assert!(source.contains(
        "const resolved = await base.upsertRemoteAgent(\"GuestAgent\", constructorPayload);"
    ));
    assert!(source.contains(
        "const resolved = await base.createRemoteAgent(\"GuestAgent\", constructorPayload, { keyed: options?.keyed ?? false, config: agentConfig, env: Object.entries(options?.env ?? {}) });"
    ));
    assert!(source.contains(
        "Connects to the keyed agent of the constructor parameters, and creates it when it is missing."
    ));
    assert!(source.contains("return this.resolved.agentId();"));
    assert!(!source.contains("Phantom"));
    assert!(!source.contains("WithConfig"));
    assert!(source.contains("invokeAndAwait("));
    assert!(source.contains("abortable(signal: AbortSignal"));
    assert!(source.contains("base.mapInvocation(await this.resolved.trigger("));
    assert!(source.contains("base.mapInvocation(await this.resolved.schedule(at, "));
    assert!(source.contains("Promise<base.Invocation<"));
    assert!(!source.contains("this.resolved.invoke("));
    assert!(!source.contains("scheduleCancelable"));
    assert!(source.contains("const __golemSchemaGraphs = {"));
    assert!(source.contains("graph: __golemSchemaGraphs.graph0()"));
    assert!(source.contains("reachable-config"));
    assert!(source.contains("18446744073709551615"));
    assert!(source.contains("requests"));
    assert!(!source.contains("\\\"id\\\":\\\"unreachable-config\\\""));
    assert!(source.contains("Invalid result value: missing result value"));
    assert!(source.contains("{ tag: 'record', fields:"));
    assert!(source.contains("{ tag: 'list', elements:"));
    assert!(source.contains("{ tag: 'map', entries:"));
    assert!(source.contains("{ tag: 'option', value:"));
    assert!(source.contains("{ tag: 'datetime', value: "));
    assert!(source.contains("n.value as base.Datetime"));
    assert!(source.contains(": bigint"));
    assert!(source.contains("{ tag: 'u64', value:"));
    assert!(!source.contains("{ tag: 'u64', value: BigInt("));
    assert!(source.contains("n.value as bigint"));
    assert!(!source.contains("Number(n.value)"));
}

#[test]
fn guest_sdk_native_shapes_generate_direct_codecs_and_compile() {
    let dir = TempDir::new().unwrap();
    let target = Utf8Path::from_path(dir.path()).unwrap();
    let native_shapes = def(
        "native-shapes",
        SchemaType::record(vec![
            crate::bridge_gen::fixtures::named_field("bool", SchemaType::bool()),
            crate::bridge_gen::fixtures::named_field("s8", SchemaType::s8()),
            crate::bridge_gen::fixtures::named_field("s16", SchemaType::s16()),
            crate::bridge_gen::fixtures::named_field("s32", SchemaType::s32()),
            crate::bridge_gen::fixtures::named_field("s64", SchemaType::s64()),
            crate::bridge_gen::fixtures::named_field("u8", SchemaType::u8()),
            crate::bridge_gen::fixtures::named_field("u16", SchemaType::u16()),
            crate::bridge_gen::fixtures::named_field("u32", SchemaType::u32()),
            crate::bridge_gen::fixtures::named_field("u64", SchemaType::u64()),
            crate::bridge_gen::fixtures::named_field("f32", SchemaType::f32()),
            crate::bridge_gen::fixtures::named_field("f64", SchemaType::f64()),
            crate::bridge_gen::fixtures::named_field("char", SchemaType::char()),
            crate::bridge_gen::fixtures::named_field("string", SchemaType::string()),
            crate::bridge_gen::fixtures::named_field(
                "variant",
                SchemaType::variant(vec![
                    crate::bridge_gen::fixtures::variant_case(
                        "payload",
                        Some(SchemaType::string()),
                    ),
                    crate::bridge_gen::fixtures::variant_case("unit", None),
                ]),
            ),
            crate::bridge_gen::fixtures::named_field(
                "enum",
                SchemaType::r#enum(vec!["red".into(), "blue".into()]),
            ),
            crate::bridge_gen::fixtures::named_field(
                "flags",
                SchemaType::flags(vec!["read".into(), "write".into()]),
            ),
            crate::bridge_gen::fixtures::named_field(
                "tuple",
                SchemaType::tuple(vec![SchemaType::string(), SchemaType::u64()]),
            ),
            crate::bridge_gen::fixtures::named_field(
                "list",
                SchemaType::list(SchemaType::string()),
            ),
            crate::bridge_gen::fixtures::named_field("bytes", SchemaType::list(SchemaType::u8())),
            crate::bridge_gen::fixtures::named_field(
                "fixed-bytes",
                SchemaType::fixed_list(SchemaType::u8(), 4),
            ),
            crate::bridge_gen::fixtures::named_field(
                "map",
                SchemaType::map(SchemaType::string(), SchemaType::u64()),
            ),
            crate::bridge_gen::fixtures::named_field(
                "option",
                SchemaType::option(SchemaType::string()),
            ),
            crate::bridge_gen::fixtures::named_field(
                "result",
                SchemaType::result(ResultSpec {
                    ok: Some(Box::new(SchemaType::u64())),
                    err: Some(Box::new(SchemaType::string())),
                }),
            ),
            crate::bridge_gen::fixtures::named_field(
                "union",
                SchemaType::union(UnionSpec {
                    branches: vec![UnionBranch {
                        tag: "text".into(),
                        body: SchemaType::string(),
                        discriminator: DiscriminatorRule::Prefix {
                            prefix: "text:".into(),
                        },
                        metadata: MetadataEnvelope::default(),
                    }],
                }),
            ),
            crate::bridge_gen::fixtures::named_field(
                "path",
                SchemaType::path(PathSpec {
                    direction: PathDirection::InOut,
                    kind: PathKind::Any,
                    allowed_mime_types: None,
                    allowed_extensions: None,
                }),
            ),
            crate::bridge_gen::fixtures::named_field(
                "url",
                SchemaType::url(UrlRestrictions::default()),
            ),
            crate::bridge_gen::fixtures::named_field("datetime", SchemaType::datetime()),
            crate::bridge_gen::fixtures::named_field("duration", SchemaType::duration()),
            crate::bridge_gen::fixtures::named_field(
                "localized-text",
                unstructured_text_schema_type(TextRestrictions {
                    languages: Some(vec!["en".into(), "de".into()]),
                    ..Default::default()
                }),
            ),
            crate::bridge_gen::fixtures::named_field(
                "png-image",
                unstructured_binary_schema_type(BinaryRestrictions {
                    mime_types: Some(vec!["image/png".into()]),
                    ..Default::default()
                }),
            ),
        ]),
    );
    let agent_type = agent(
        "CodecAgent",
        "typescript",
        vec![field("value", ref_to("native-shapes"))],
        vec![method(
            "roundtrip",
            vec![field("value", ref_to("native-shapes"))],
            Some(ref_to("native-shapes")),
        )],
        vec![native_shapes],
        AgentMode::Durable,
    );
    generate_and_compile_with_mode(agent_type, target, TypeScriptBridgeMode::GuestWasmRpc);

    let source = std::fs::read_to_string(
        target.join("codec-agent-guest-client/codec-agent-guest-client.ts"),
    )
    .unwrap();
    assert!(source.contains("function encodeNativeShapes(value: NativeShapes): base.SchemaValue"));
    assert!(source.contains("function decodeNativeShapes(value: base.SchemaValue): NativeShapes"));
    assert!(source.contains("{ tag: 's64', value:"));
    assert!(source.contains("{ tag: 'u64', value:"));
    assert!(source.contains("n.value as bigint"));
    assert!(source.contains("{ tag: 'record', fields:"));
    assert!(source.contains("{ tag: 'variant', caseIndex:"));
    assert!(source.contains("{ tag: 'enum', caseIndex"));
    assert!(source.contains("{ tag: 'flags', flags:"));
    assert!(source.contains("{ tag: 'tuple', elements:"));
    assert!(source.contains("{ tag: 'list', elements:"));
    assert!(source.contains("{ tag: 'fixed-list', elements:"));
    assert!(source.contains("new Uint8Array(n.elements.map"));
    assert!(source.contains("entries()).map((entry: any) => ({ key:"));
    assert!(source.contains("n.entries.map((entry: any) => ["));
    assert!(!source.contains("map((entry: any) => [ {"));
    assert!(source.contains("{ tag: 'option', value:"));
    assert!(source.contains("{ tag: 'result', result:"));
    assert!(source.contains("result: base.Result<bigint, string>"));
    assert!(source.contains("base.Result.ok("));
    assert!(source.contains("v.tag === 'ok'"));
    assert!(!source.contains("'ok' in v"));
    assert!(source.contains("{ tag: 'union', unionTag:"));
    assert!(source.contains("n.unionTag"));
    assert!(source.contains("{ tag: 'path', value:"));
    assert!(source.contains("{ tag: 'url', value:"));
    assert!(source.contains("{ tag: 'datetime', value: "));
    assert!(source.contains("n.value as base.Datetime"));
    assert!(source.contains("{ tag: 'duration', nanoseconds:"));
    assert!(source.contains("base.UnstructuredTextType<['en', 'de']>"));
    assert!(source.contains("base.UnstructuredBinaryType<['image/png']>"));
    assert!(source.contains("payload: { tag: 'text', text: v.val, language: v.languageCode }"));
    assert!(
        source.contains(
            "payload: { tag: 'binary', bytes: v.val as Uint8Array, mimeType: v.mimeType }"
        )
    );
    assert!(source.contains("{ tag: 'url', value: v.val as string }"));
    assert!(
        source.contains("base.UnstructuredText.fromInline(n.payload.text, n.payload.language)")
    );
    assert!(
        source.contains("base.UnstructuredBinary.fromInline(n.payload.bytes, n.payload.mimeType)")
    );
    assert!(source.contains("throw new Error(`Invalid enum case index ${__i}`)"));
    assert!(!source.contains("{ kind:"));
}

#[test]
fn guest_generation_compiles_host_managed_capability_methods() {
    let dir = TempDir::new().unwrap();
    let target = Utf8Path::from_path(dir.path()).unwrap();
    let capability_tuple = SchemaType::tuple(vec![
        SchemaType::secret(Default::default()),
        SchemaType::quota_token(Default::default()),
        SchemaType::permission_card(Default::default()),
        SchemaType::permission_card(PermissionCardSpec { polymorphic: true }),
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
        variant_case(
            "template",
            Some(SchemaType::permission_card(PermissionCardSpec {
                polymorphic: true,
            })),
        ),
    ]);
    let agent_type = agent(
        "CapabilityAgent",
        "typescript",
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
    generate_and_compile_with_mode(agent_type, target, TypeScriptBridgeMode::GuestWasmRpc);

    let source = std::fs::read_to_string(
        target.join("capability-agent-guest-client/capability-agent-guest-client.ts"),
    )
    .unwrap();
    for capability_type in [
        "base.SecretHandle",
        "base.QuotaToken",
        "base.PermissionCard",
        "base.PolymorphicPermissionCard",
    ] {
        assert!(
            source.contains(capability_type),
            "missing generated capability type {capability_type}:\n{source}"
        );
    }
    for codec in [
        "base.secretHandleToSchemaValue(",
        "base.secretHandleFromSchemaValue(",
        "base.quotaTokenToSchemaValue(",
        "base.quotaTokenFromSchemaValue(",
        "base.permissionCardToSchemaValue(",
        "base.permissionCardFromSchemaValue(",
        "base.polymorphicPermissionCardToSchemaValue(",
        "base.polymorphicPermissionCardFromSchemaValue(",
    ] {
        assert!(
            source.contains(codec),
            "missing generated capability codec {codec}:\n{source}"
        );
    }
}

#[test]
fn guest_polymorphic_permission_cards_map_to_their_own_card_type_and_compile() {
    let dir = TempDir::new().unwrap();
    let target = Utf8Path::from_path(dir.path()).unwrap();
    let concrete = || SchemaType::permission_card(PermissionCardSpec { polymorphic: false });
    let template = || SchemaType::permission_card(PermissionCardSpec { polymorphic: true });
    let agent_type = agent(
        "CardAgent",
        "typescript",
        vec![],
        vec![
            method(
                "delegate",
                vec![field("concrete", concrete()), field("template", template())],
                Some(template()),
            ),
            method("concreteBack", vec![], Some(concrete())),
        ],
        vec![],
        AgentMode::Durable,
    );
    let package_dir = target.join(bridge_client_directory_name(
        &agent_type.type_name,
        BridgeMode::Guest,
    ));
    let mut generator = TypeScriptBridgeGenerator::new_with_mode(
        agent_type,
        &package_dir,
        true,
        TypeScriptBridgeMode::GuestWasmRpc,
    )
    .unwrap();
    generator.generate().unwrap();

    let source = std::fs::read_to_string(package_dir.join("card-agent-guest-client.ts")).unwrap();
    for expected in [
        "base.PolymorphicPermissionCard",
        "base.PermissionCard",
        "base.polymorphicPermissionCardToSchemaValue(",
        "base.polymorphicPermissionCardFromSchemaValue(",
        "base.permissionCardToSchemaValue(",
        "base.permissionCardFromSchemaValue(",
    ] {
        assert!(
            source.contains(expected),
            "missing generated card mapping {expected}:\n{source}"
        );
    }

    let test_path = package_dir.join("test.ts");
    let mut test = std::fs::read_to_string(&test_path).unwrap_or_default();
    test.push_str(
        r#"
import { CardAgent as CardAgentClient } from './card-agent-guest-client';
import type { bridge as sdkBridge } from '@golemcloud/golem-ts-sdk';

export async function cardKindUsage(
  concrete: sdkBridge.PermissionCard,
  template: sdkBridge.PolymorphicPermissionCard,
): Promise<void> {
  const client = await CardAgentClient.upsert();
  const returned: sdkBridge.PolymorphicPermissionCard = await client.delegate(concrete, template);
  const back: sdkBridge.PermissionCard = await client.concreteBack();
  // @ts-expect-error a concrete card is not a template card
  await client.delegate(concrete, concrete);
  // @ts-expect-error a template card is not a concrete card
  await client.delegate(template, template);
  // @ts-expect-error a polymorphic result is not a concrete card
  const wrong: sdkBridge.PermissionCard = await client.delegate(concrete, template);
  void [returned, back, wrong];
}
"#,
    );
    std::fs::write(&test_path, test).unwrap();
    install_and_build(&package_dir);
}

#[test]
fn guest_scope_card_options_are_generated_reserved_and_compile() {
    let dir = TempDir::new().unwrap();
    let target = Utf8Path::from_path(dir.path()).unwrap();
    let agent_type = agent(
        "ScopedAgent",
        "typescript",
        vec![],
        vec![
            method(
                "run",
                vec![field("value", SchemaType::string())],
                Some(SchemaType::string()),
            ),
            method("withScopeCard", vec![], None),
            method("scopeCard", vec![], Some(SchemaType::u32())),
            method("then", vec![], Some(SchemaType::string())),
        ],
        vec![],
        AgentMode::Durable,
    );
    let package_dir = target.join(bridge_client_directory_name(
        &agent_type.type_name,
        BridgeMode::Guest,
    ));
    let mut generator = TypeScriptBridgeGenerator::new_with_mode(
        agent_type,
        &package_dir,
        true,
        TypeScriptBridgeMode::GuestWasmRpc,
    )
    .unwrap();
    generator.generate().unwrap();

    let source = std::fs::read_to_string(package_dir.join("scoped-agent-guest-client.ts")).unwrap();
    assert!(source.contains("readonly scopeCard: base.ScopeCard | undefined;"));
    assert!(source.contains("withScopeCard(scopeCard: base.ScopeCard | undefined): ScopedAgent"));
    assert!(source.contains("return new ScopedAgent(this.resolved, scopeCard);"));
    // The plain and abortable calls use the client default; the per-call option maps `null` to
    // no scope card instead of falling back to the default.
    assert!(source.contains("__await(undefined, this.scopeCard, ...__args)"));
    assert!(source.contains("__await(signal, this.scopeCard, ...__args)"));
    assert!(
        source.contains("=> __await(undefined, scopeCard ?? undefined, ...__args)")
            && source.contains("withScopeCard: (scopeCard: base.ScopeCard | null, ...__args: ["),
        "missing per-call scope-card option:\n{source}"
    );
    assert!(source.contains("__encode(__args), signal, scopeCard)"));
    // Agent methods named like the new members are renamed instead of shadowing them.
    assert!(source.contains("readonly withScopeCard1: {"));
    assert!(source.contains("readonly scopeCard1: {"));
    // The client of the async factories is not a thenable.
    assert!(source.contains("readonly then1: {"));
    assert!(!source.contains("readonly then: {"));

    let test_path = package_dir.join("test.ts");
    let mut test = std::fs::read_to_string(&test_path).unwrap_or_default();
    test.push_str(
        r#"
import { ScopedAgent as ScopedAgentClient } from './scoped-agent-guest-client';
import type { bridge as sdkBridge } from '@golemcloud/golem-ts-sdk';

export async function scopeCardUsage(
  scope: sdkBridge.ScopeCard,
  card: sdkBridge.PermissionCard,
): Promise<void> {
  const client = (await ScopedAgentClient.upsert()).withScopeCard(scope);
  const viaDefault: string = await client.run('x');
  const withoutScope: string = await client.run.withScopeCard(null, 'x');
  const withScope: string = await client.run.withScopeCard(scope, 'x');
  const cleared: ScopedAgentClient = client.withScopeCard(undefined);
  await cleared.withScopeCard1();
  const count: number = await cleared.scopeCard1();
  const thenResult: string = await cleared.then1();
  // @ts-expect-error a persistent permission card is not a scope card
  await client.run.withScopeCard(card, 'x');
  // @ts-expect-error the client default must be a scope card
  client.withScopeCard(card);
  void [viaDefault, withoutScope, withScope, count, thenResult];
}
"#,
    );
    std::fs::write(&test_path, test).unwrap();
    install_and_build(&package_dir);
}

#[test]
fn guest_ephemeral_generation_uses_metadata_runtime_calls() {
    let dir = TempDir::new().unwrap();
    let target = Utf8Path::from_path(dir.path()).unwrap();
    let agent_type = agent(
        "EphemeralGuest",
        "typescript",
        vec![],
        vec![method("run", vec![], Some(SchemaType::string()))],
        vec![],
        AgentMode::Ephemeral,
    );
    let mut generator = TypeScriptBridgeGenerator::new_with_mode(
        agent_type,
        target,
        false,
        TypeScriptBridgeMode::GuestWasmRpc,
    )
    .unwrap();
    generator.generate().unwrap();
    let source = std::fs::read_to_string(target.join("ephemeral-guest-guest-client.ts")).unwrap();
    assert!(source.contains("static async upsert("));
    assert!(!source.contains("static async create("));
    assert!(!source.contains("static async getById("));
    assert!(!source.contains("agentId("));
    assert!(source.contains("invokeAndAwaitWithMetadata("));
    assert!(source.contains(".trigger(\"run\", __encode(__args))"));
    assert!(source.contains(".schedule(at, \"run\", __encode(__args))"));
    assert!(!source.contains("invokeWithMetadata("));
    assert!(!source.contains("scheduleWithMetadata("));
    assert!(!source.contains("scheduleCancelable"));
    assert!(source.contains(
        "const resolved = await base.upsertRemoteAgent(\"EphemeralGuest\", constructorPayload);"
    ));
    assert!(
        source.contains(
            "Connects to the agent type; each invocation runs on a new one-shot instance."
        )
    );
}

#[test]
fn external_generation_keeps_rest_runtime_and_name() {
    let dir = TempDir::new().unwrap();
    let target = Utf8Path::from_path(dir.path()).unwrap();
    let mut generator = TypeScriptBridgeGenerator::new(
        agent(
            "External",
            "typescript",
            vec![
                field("signed", SchemaType::s64()),
                field("unsigned", SchemaType::u64()),
            ],
            vec![
                method(
                    "signed",
                    vec![field("value", SchemaType::s64())],
                    Some(SchemaType::s64()),
                ),
                method(
                    "unsigned",
                    vec![field("value", SchemaType::u64())],
                    Some(SchemaType::u64()),
                ),
            ],
            vec![],
            AgentMode::Durable,
        ),
        target,
        false,
    )
    .unwrap();
    generator.generate().unwrap();
    let source = std::fs::read_to_string(target.join("external-client.ts")).unwrap();
    assert!(source.contains("@golemcloud/golem-ts-bridge"));
    assert!(source.contains("export function configure("));
    assert!(source.contains("signed: bigint"));
    assert!(source.contains("unsigned: bigint"));
    assert!(source.contains("{ kind: 's64', value:"));
    assert!(source.contains("{ kind: 'u64', value:"));
    assert!(source.contains("BigInt("), "{source}");
    assert!(!source.contains("signed: number"));
    assert!(!source.contains("unsigned: number"));
    assert!(source.contains(
        "Addresses the keyed agent of the constructor parameters. The server creates it on the first invocation when it is missing."
    ));
    assert!(source.contains("static async create("));
    assert!(source.contains("static async getById(agentId: base.AgentId)"));
    assert!(source.contains("async agentId()"));
}

#[test]
fn external_rest_generation_uses_native_null_float_and_local_result_validation() {
    let dir = TempDir::new().unwrap();
    let target = Utf8Path::from_path(dir.path()).unwrap();
    let unit_result = SchemaType::result(ResultSpec {
        ok: None,
        err: None,
    });
    generate_and_compile(
        agent(
            "NativeValueAgent",
            "typescript",
            vec![],
            vec![
                method(
                    "encode",
                    vec![
                        field("optional", SchemaType::option(SchemaType::string())),
                        field("float", SchemaType::f64()),
                        field("result", unit_result.clone()),
                    ],
                    Some(unit_result),
                ),
                method("float", vec![], Some(SchemaType::f64())),
            ],
            vec![],
            AgentMode::Durable,
        ),
        target,
    );
    let source = std::fs::read_to_string(
        generated_package_dir(target, "native-value-agent").join("native-value-agent-client.ts"),
    )
    .unwrap();
    assert!(source.contains("base.encodeOption("));
    assert!(source.contains("{ tag: 'ok', value: null }"));
    assert!(source.contains("{ tag: 'err', value: null }"));
    for tag in ["nan", "positive-infinity", "negative-infinity"] {
        assert!(source.contains(&format!("$float: '{tag}'")), "{source}");
    }
    assert!(source.contains("Number.NaN"));
    assert!(source.contains("Number.POSITIVE_INFINITY"));
    assert!(source.contains("Number.NEGATIVE_INFINITY"));
    assert!(source.contains(".validate(__out.value, 'none')"));
}

#[test]
fn a2a_handler_clients_compile_in_both_modes() {
    for mode in [
        TypeScriptBridgeMode::ExternalRest,
        TypeScriptBridgeMode::GuestWasmRpc,
    ] {
        let dir = TempDir::new().unwrap();
        let target = Utf8Path::from_path(dir.path()).unwrap();
        generate_and_compile_with_mode(
            crate::bridge_gen::fixtures::a2a_handler_agent("typescript"),
            target,
            mode,
        );
    }
}

#[test]
fn external_streaming_multimodal_constructor_and_method_compile() {
    let dir = TempDir::new().unwrap();
    let target = Utf8Path::from_path(dir.path()).unwrap();
    let constructor_parts = multimodal(vec![variant_case("text", Some(SchemaType::string()))]);
    let method_parts = multimodal(vec![
        variant_case("text", Some(SchemaType::string())),
        variant_case("bytes", Some(SchemaType::stream(Some(SchemaType::u8())))),
    ]);
    generate_and_compile(
        agent(
            "MultimodalStreamAgent",
            "typescript",
            vec![field("parts", constructor_parts)],
            vec![
                method(
                    "exchange",
                    vec![field("parts", method_parts.clone())],
                    Some(method_parts),
                ),
                method(
                    "empty-check",
                    vec![field("input", SchemaType::stream(Some(SchemaType::u8())))],
                    Some(SchemaType::tuple(vec![])),
                ),
            ],
            vec![],
            AgentMode::Durable,
        ),
        target,
    );
    let source = std::fs::read_to_string(
        generated_package_dir(target, "multimodal-stream-agent")
            .join("multimodal-stream-agent-client.ts"),
    )
    .unwrap();
    assert!(
        source.contains("(multimodalInput).map((v: any)"),
        "{source}"
    );
    assert!(
        source.contains("(__multimodalInput).map((v: any)"),
        "{source}"
    );
    assert!(source.contains("v.type === \"text\""), "{source}");
    assert!(source.contains("v.value"), "{source}");
    assert!(
        source.contains("return { type: \"text\" as const, value:"),
        "{source}"
    );
    assert!(
        source.contains("const __validatedResult =") && source.contains("return [];"),
        "empty tuple streaming results must validate before decoding: {source}"
    );
    assert_eq!(
        source.matches(".validate((value as any).value").count(),
        2,
        "each streaming result must perform one local validation: {source}"
    );
    assert!(
        source.contains("const __validatedItem =")
            && source.matches(".validate(item,").count() == 1,
        "stream-item validation must be evaluated once before decoding: {source}"
    );

    let package = generated_package_dir(target, "multimodal-stream-agent");
    std::fs::write(
        package.join("runtime-test.mjs"),
        r#"import assert from 'node:assert/strict';
import http from 'node:http';
import { WebSocketServer } from 'ws';
import { agentStream } from '@golemcloud/golem-ts-bridge';
import { MultimodalStreamAgent, configure } from './multimodal-stream-agent-client.js';

const server = http.createServer((req, res) => {
  res.setHeader('Content-Type', 'application/json');
  if (req.url === '/v1/me/token') return res.end(JSON.stringify({ accountId: 'account' }));
  if (req.url.startsWith('/v1/me/visible-environments?')) return res.end(JSON.stringify({ values: [
    { account: { id: 'account' }, application: { name: 'app' }, environment: { id: 'env-id', name: 'env' } },
  ] }));
  res.statusCode = 404;
  res.end('{}');
});
const wss = new WebSocketServer({ server, path: '/v1/runtime/envs/env-id/invoke-agent-session' });
await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
const port = server.address().port;
let connection = 0;
const accepted = (start, mappings = []) => ({
  version: 1, type: 'invocationAccepted', attemptId: start.attemptId,
  agentId: '00000000-0000-0000-0000-000000000001',
  idempotencyKey: '00000000-0000-0000-0000-000000000002', sessionToken: 'session', mappings,
});
const finish = (socket) => socket.send(JSON.stringify({
  version: 1, type: 'invocationFinished', outcome: { kind: 'success' },
}));
const provisionalRef = (value) => {
  if (value && typeof value === 'object') {
    if (typeof value.provisionalRef === 'string') return value.provisionalRef;
    for (const nested of Object.values(value)) {
      const found = provisionalRef(nested);
      if (found) return found;
    }
  }
};
wss.on('connection', (socket) => socket.once('message', (raw) => {
  const start = JSON.parse(raw);
  connection += 1;
  if (connection === 1) {
    socket.send(JSON.stringify(accepted(start, [
      { channel: 2, direction: 'output', streamToken: 'output' },
    ])));
    socket.send(JSON.stringify({
      version: 1, type: 'invocationResult', mappings: [],
      result: {
        kind: 'value',
        graph: { root: { kind: 'list', value: { element: { kind: 'variant', value: { cases: [
          { name: 'text', payload: { kind: 'string', value: {} } },
          { name: 'bytes', payload: { kind: 'stream', value: { inner: { kind: 'u8', value: {} } } } },
        ] } } } } },
        value: { kind: 'list', value: { elements: [
          { kind: 'variant', value: { case: 1, payload: { kind: 'stream', value: { streamToken: 'output' } } } },
        ] } },
      },
    }));
    socket.send(JSON.stringify({
      version: 1, type: 'stream-end', channel: 2, direction: 'output', sequence: '0',
      cursorToken: 'cursor-end', outcome: { kind: 'finished' },
    }));
    finish(socket);
  } else {
    const provisional = provisionalRef(start.methodParameters);
    socket.send(JSON.stringify(accepted(start, [{
      channel: 1, direction: 'input', streamToken: 'input', provisionalRef: provisional,
      inputHighWater: { sequence: '0', terminal: false },
    }])));
    socket.send(JSON.stringify({
      version: 1, type: 'invocationResult', mappings: [],
      result: { kind: 'value', graph: { root: { kind: 'u32', value: {} } }, value: { kind: 'u32', value: 7 } },
    }));
    finish(socket);
  }
}));

configure({
  server: { type: 'custom', url: `http://127.0.0.1:${port}`, token: 'test' },
  application: 'app', environment: 'env',
});
const constructorValue = { kind: 'record', value: { fields: [
  { kind: 'list', value: { elements: [
    { kind: 'variant', value: { case: 0, payload: { kind: 'string', value: 'constructor' } } },
  ] } },
] } };
const remote = new MultimodalStreamAgent(constructorValue, undefined, constructorValue);
const output = await remote.exchange([{ type: 'text', value: 'request' }]);
assert.equal(output[0].type, 'bytes');
assert.equal(typeof output[0].value[Symbol.asyncIterator], 'function');
await assert.rejects(
  remote.empty_check(agentStream((async function* () {})())),
  /tuple/i,
);
for (const client of wss.clients) client.terminate();
await new Promise((resolve) => wss.close(resolve));
await new Promise((resolve) => server.close(resolve));
"#,
    )
    .unwrap();
    assert!(
        std::process::Command::new("npm")
            .args(["install", "--no-save", "ws"])
            .current_dir(&package)
            .status()
            .unwrap()
            .success()
    );
    let output = std::process::Command::new("node")
        .arg("runtime-test.mjs")
        .current_dir(&package)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "generated multimodal runtime test failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn external_streaming_generation_compiles_recursive_streams() {
    let dir = TempDir::new().unwrap();
    let target_dir = Utf8Path::from_path(dir.path()).unwrap();
    let mut agent_type = agent(
        "StreamingAgent",
        "typescript",
        vec![field(
            "tenant",
            SchemaType::U32 {
                restrictions: Some(NumericRestrictions {
                    min: Some(NumericBound::Unsigned(7)),
                    max: Some(NumericBound::Unsigned(4_294_967_295)),
                    unit: None,
                }),
                metadata: MetadataEnvelope::default(),
            },
        )],
        vec![
            method(
                "exchange",
                vec![field(
                    "input",
                    SchemaType::record(vec![
                        named_field(
                            "chunks",
                            SchemaType::list(SchemaType::stream(Some(SchemaType::binary(
                                BinaryRestrictions::default(),
                            )))),
                        ),
                        named_field("exact-count", SchemaType::u64()),
                        named_field(
                            "amount",
                            SchemaType::Quantity {
                                spec: QuantitySpec {
                                    base_unit: "kg".to_string(),
                                    allowed_suffixes: Vec::new(),
                                    min: None,
                                    max: None,
                                },
                                metadata: MetadataEnvelope::default(),
                            },
                        ),
                    ]),
                )],
                Some(SchemaType::option(SchemaType::stream(Some(
                    SchemaType::u8(),
                )))),
            ),
            method("status", vec![], Some(SchemaType::string())),
            method(
                "document",
                vec![field("input", SchemaType::stream(Some(SchemaType::u8())))],
                Some(ref_to("Document")),
            ),
            method(
                "attachment",
                vec![field("input", SchemaType::stream(Some(SchemaType::u8())))],
                Some(ref_to("Attachment")),
            ),
        ],
        vec![
            def(
                "Document",
                unstructured_text_schema_type(TextRestrictions::default()),
            ),
            def(
                "Attachment",
                unstructured_binary_schema_type(BinaryRestrictions::default()),
            ),
        ],
        AgentMode::Durable,
    );
    agent_type.config = vec![local_config(
        vec!["limits", "maximum"],
        SchemaType::U64 {
            restrictions: Some(NumericRestrictions {
                min: Some(NumericBound::Unsigned(9_007_199_254_740_993)),
                max: Some(NumericBound::Unsigned(u64::MAX)),
                unit: None,
            }),
            metadata: MetadataEnvelope::default(),
        },
    )];
    generate_and_compile(agent_type, target_dir);
    let source = std::fs::read_to_string(
        generated_package_dir(target_dir, "streaming-agent").join("streaming-agent-client.ts"),
    )
    .unwrap();
    assert!(source.contains("createStreamingRemoteMethod"));
    assert!(source.contains("AgentStream<base.AgentBinary>"));
    assert!(source.contains("base.UnstructuredBinary.toSchemaValue"));
    assert!(source.contains("base.UnstructuredBinary.fromSchemaValue"));
    assert!(source.contains("AgentStream<number>"));
    assert!(source.contains(": bigint;"));
    assert!(source.contains("amount: base.QuantityValue"));
    assert!(source.contains(
        "options?: { keyed?: boolean; config?: { \"limits\"?: { \"maximum\"?: bigint } }; env?: Record<string, string> }"
    ));
    assert!(source.contains("base.publicValueCodec"));
    let create_source = source
        .split_once("static async create(")
        .unwrap()
        .1
        .split("\n  static async ")
        .next()
        .unwrap();
    assert_eq!(
        create_source
            .matches("const configValue = base.publicValueCodec(")
            .count(),
        1,
        "create must project each supplied config value exactly once"
    );
    assert!(source.contains(".validate(") && source.contains("'none'"));
    assert!(source.contains("'provisional'"));
    assert!(source.contains("\"stable\""));
    assert!(source.contains("target: this.__getPublicTarget(), config: [],"));
    assert!(!source.contains("publicConfig"));
    assert!(source.contains("path: [\"limits\",\"maximum\"]"));
    assert!(source.contains("base.UnstructuredText.toSchemaValue"));
    assert!(source.contains("base.UnstructuredText.fromSchemaValue"));
    for line in source
        .lines()
        .filter(|line| line.contains(".push({ path: [\"limits\",\"maximum\"]"))
    {
        assert!(
            line.contains("value: configValue"),
            "config is not application JSON: {line}"
        );
        assert!(
            !line.contains("kind:"),
            "config is tagged schema JSON: {line}"
        );
    }
    assert!(source.contains("val: 9007199254740993n"));
    assert!(source.contains("val: 18446744073709551615n"));
    assert!(!source.contains("triggerExchange"));
    assert!(!source.contains("scheduleExchange"));
    for line in source.lines().filter(|line| {
        line.starts_with("function encodePublic") || line.starts_with("function decodePublic")
    }) {
        let name = line
            .split_once('(')
            .map(|(signature, _)| signature.trim_start_matches("function "))
            .unwrap();
        assert!(
            !line.contains(&format!("return {name}(value, stream)")),
            "generated public codec helper calls itself recursively: {line}"
        );
    }
}

#[test]
fn external_streaming_generation_uses_binary_lane_for_referenced_u8() {
    let dir = TempDir::new().unwrap();
    let target_dir = Utf8Path::from_path(dir.path()).unwrap();
    let agent_type = agent(
        "ReferencedByteStreamAgent",
        "typescript",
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
    );

    generate_and_compile(agent_type, target_dir);
    let source = std::fs::read_to_string(
        generated_package_dir(target_dir, "referenced-byte-stream-agent")
            .join("referenced-byte-stream-agent-client.ts"),
    )
    .unwrap();
    assert!(
        source.contains(", \"u8\")") && source.contains(", \"u8\");"),
        "stream<ref ByteAlias -> ref Byte -> u8> must use the direct packed-u8 lane:\n{source}"
    );
}

#[test]
fn test_type_naming_ts_foo_agent() {
    test_type_naming::<TypeScriptTypeName>(GuestLanguage::TypeScript, "FooAgent");
}

#[test]
fn test_type_naming_rust_foo_agent_for_ts_bridge() {
    test_type_naming::<TypeScriptTypeName>(GuestLanguage::Rust, "FooAgent");
}

#[test]
fn guest_tool_client_tree_compiles_and_uses_sdk_native_protocol() {
    let mut tool = grep_tool();
    let root_body = tool.commands.nodes[0].body.as_mut().unwrap();
    let mut same_payload_error = root_body.errors[0].clone();
    same_payload_error.name = "bad-query".to_string();
    root_body.errors.push(same_payload_error);
    let mut second_unit_error = root_body.errors[1].clone();
    second_unit_error.name = "unavailable".to_string();
    root_body.errors.push(second_unit_error);
    root_body.stdin = Some(StreamSpec {
        doc: Default::default(),
        mime: vec![],
        required: false,
    });
    root_body.stdout = Some(StreamSpec {
        doc: Default::default(),
        mime: vec![],
        required: false,
    });
    let package_name = tool_bridge_client_directory_name("grep");
    let dir = TempDir::new().unwrap();
    let package_dir = Utf8Path::from_path(dir.path()).unwrap().join(&package_name);
    let mut generator = TypeScriptToolBridgeGenerator::new(tool, &package_dir, true).unwrap();
    generator.generate().unwrap();

    let source = std::fs::read_to_string(package_dir.join(format!("{package_name}.ts"))).unwrap();
    assert!(source.contains("base.createToolClientRuntime(\"grep\")"));
    assert!(source.contains("type ToolInputStream = base.ToolInputStream;"));
    assert!(source.contains("grep(") && source.contains("base.StartedToolInvocation<string[]>"));
    assert!(source.contains("replace(") && source.contains("base.StartedToolInvocation<void>"));
    assert!(source.contains("this.runtime.start([], typedInput, stdin, true, false)"));
    assert!(
        source.contains("this.runtime.start([\"replace\"], typedInput, undefined, true, false)")
    );
    assert!(source.contains("[...this.inherited"));
    assert!(source.contains("{ tag: 'record', fields }"));
    assert!(source.contains("const __golemSchemaGraphs = {"));
    assert!(source.contains("typedInput = { graph: __golemSchemaGraphs.graph"));
    assert!(source.contains("base.splitToolRpcError(error, (name, payload) =>"));
    assert!(source.contains(
        "function decodeGrepError(name: string, typed: base.TypedSchemaValue): GrepError | undefined"
    ));
    for shape in [
        "name === \"bad-pattern\"",
        "return { tag: \"BadPattern\", value:",
        "name === \"bad-query\"",
        "return { tag: \"BadQuery\", value:",
        "name === \"io\"",
        "return { tag: \"Io\" }",
        "name === \"unavailable\"",
        "return { tag: \"Unavailable\" }",
        "if (declared === undefined) throw { tag: 'rpc', error: error }",
        "return undefined",
    ] {
        assert!(source.contains(shape), "missing {shape}:\n{source}");
    }
    assert!(
        source.contains("base.schemaValueConforms(expectedResultGraph, invocationResult.result)")
    );
    assert!(source.contains("base.typedSchemaValueConforms(expectedGraph, typed)"));
    assert!(source.contains(
        "base.startedToolInvocation(invocation.stdout, invocation.stderr, settledResult, () => invocation.cancel())"
    ));
    assert!(source.contains("invocation.cancel(); throw protocol('tool invocation did not provide declared stdout stream')"));
    assert!(source.contains("tool result did not contain a value"));
    assert!(source.contains("tool result unexpectedly contained a value"));
    assert!(source.contains(
        "const settledResult = base.mapSettledToolResult(invocation.settledResult, (invocationResult)"
    ));
    assert!(source.contains("export type ColorMode"));
    assert!(!source.contains("golem-ts-bridge"));
    assert!(!source.contains("kind: 'record'"));
    std::fs::write(
        package_dir.join(format!("{package_name}.ts")),
        format!(
            "{source}\n\ndeclare const consumer: GrepClient;\nconst started = consumer.grep(...([] as unknown as Parameters<typeof consumer.grep>));\nconst stdout: ReadableStream<Uint8Array> | undefined = started.stdout;\nconst result: Promise<string[]> = started.result;\nstarted.cancel();\nconst collected: Promise<base.CollectedToolInvocation<string[]>> = started.collect();\nvoid stdout; void result; void collected;\n"
        ),
    )
    .unwrap();
    install_and_build(&package_dir);
}

#[test]
fn guest_tool_with_unstructured_result_compiles() {
    let mut tool = grep_tool();
    tool.commands.nodes[0]
        .body
        .as_mut()
        .unwrap()
        .result
        .as_mut()
        .unwrap()
        .type_ = unstructured_text_schema_type(TextRestrictions {
        languages: Some(vec!["en".into()]),
        ..Default::default()
    });
    let package_name = tool_bridge_client_directory_name("grep");
    let dir = TempDir::new().unwrap();
    let package_dir = Utf8Path::from_path(dir.path()).unwrap().join(&package_name);
    TypeScriptToolBridgeGenerator::new(tool, &package_dir, true)
        .unwrap()
        .generate()
        .unwrap();
    let source = std::fs::read_to_string(package_dir.join(format!("{package_name}.ts"))).unwrap();
    assert!(source.contains("const invocationOutcome = await invocation.settledResult"));
    install_and_build(&package_dir);
}

#[test]
fn guest_tool_generation_escapes_identifiers_and_emits_exact_bigints() {
    let mut tool = grep_tool();
    tool.commands.nodes[0].name = "constructor".to_string();
    tool.commands.nodes[0].globals.options[0].long = "encodeColorMode".to_string();
    tool.commands.nodes[0].globals.flags[0].long = "protocol".to_string();
    let body = tool.commands.nodes[0].body.as_mut().unwrap();
    body.positionals.fixed[0].name = "base".to_string();
    body.positionals.fixed[0].type_ = SchemaType::U64 {
        restrictions: Some(NumericRestrictions {
            min: Some(NumericBound::Unsigned(1)),
            max: Some(NumericBound::Unsigned(u64::MAX)),
            unit: None,
        }),
        metadata: MetadataEnvelope::default(),
    };
    body.options[0].long = "decodeConstructorError".to_string();
    body.flags[0].long = "await".to_string();
    let package_name = tool_bridge_client_directory_name("constructor");
    let dir = TempDir::new().unwrap();
    let package_dir = Utf8Path::from_path(dir.path()).unwrap().join(&package_name);
    TypeScriptToolBridgeGenerator::new(tool, &package_dir, true)
        .unwrap()
        .generate()
        .unwrap();
    let source = std::fs::read_to_string(package_dir.join(format!("{package_name}.ts"))).unwrap();
    assert!(source.contains("async constructor1("));
    assert!(source.contains("base1: bigint"));
    assert!(source.contains("protocol1: boolean"));
    assert!(source.contains("decodeConstructorError1: number"));
    assert!(source.contains("await_: number"));
    assert!(source.contains("encodeColorMode1: ColorMode"));
    assert!(source.contains("{ tag: 'unsigned', val: 18446744073709551615n }"));
    install_and_build(&package_dir);
}

fn generate_and_compile(agent_type: AgentTypeSchema, target_dir: &Utf8Path) {
    generate_and_compile_with_mode(agent_type, target_dir, TypeScriptBridgeMode::ExternalRest);
}

fn generate_and_compile_with_mode(
    agent_type: AgentTypeSchema,
    target_dir: &Utf8Path,
    mode: TypeScriptBridgeMode,
) {
    let bridge_mode = match mode {
        TypeScriptBridgeMode::ExternalRest => BridgeMode::External,
        TypeScriptBridgeMode::GuestWasmRpc => BridgeMode::Guest,
    };
    let package_name = bridge_client_directory_name(&agent_type.type_name, bridge_mode);
    let package_dir = target_dir.join(package_name);
    let mut generator =
        TypeScriptBridgeGenerator::new_with_mode(agent_type, &package_dir, true, mode).unwrap();
    generator.generate().unwrap();
    install_and_build(&package_dir);
}

fn install_and_build(package_dir: &Utf8Path) {
    assert!(
        std::process::Command::new("npm")
            .arg("install")
            .current_dir(package_dir)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new("npm")
            .arg("run")
            .arg("build")
            .current_dir(package_dir)
            .status()
            .unwrap()
            .success()
    );
}

fn generated_package_dir(target_dir: &Utf8Path, package_name: &str) -> Utf8PathBuf {
    target_dir.join(format!("{package_name}-client"))
}

#[test]
fn http_router_bridge_rejection_uses_kind_not_name() {
    let corpus: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../golem-service-base/tests/fixtures/http-handlers/corpus.json"
    ))
    .unwrap();
    let dir = TempDir::new().unwrap();
    let path = Utf8Path::from_path(dir.path()).unwrap();
    for mode in [
        TypeScriptBridgeMode::ExternalRest,
        TypeScriptBridgeMode::GuestWasmRpc,
    ] {
        let mut metadata = agent(
            "HttpRouterLookingName",
            "typescript",
            vec![],
            vec![],
            vec![],
            AgentMode::Durable,
        );
        let regular_files_id = "tooling-regular-files-still-callable";
        let regular_files_case = corpus["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|case| case["id"] == regular_files_id)
            .unwrap();
        metadata.http_mount = Some(HttpMountDetails {
            path_prefix: vec![],
            auth_details: None,
            phantom_agent: false,
            agent_id_binding: None,
            create_route: None,
            cors_options: CorsOptions {
                allowed_patterns: vec![],
            },
            webhook_suffix: vec![],
            static_bindings: vec![],
            filesystem_bindings: FileMapping::compile_list(
                regular_files_case["input"]["filesystem_bindings"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|mapping| (mapping[0].as_str().unwrap(), mapping[1].as_str().unwrap())),
            )
            .unwrap(),
            file_response_headers: vec![],
            openapi_provider_method: None,
        });
        assert_eq!(
            TypeScriptBridgeGenerator::new_with_mode(metadata.clone(), path, false, mode).is_ok(),
            regular_files_case["expect"]["included"].as_bool().unwrap(),
            "{regular_files_id}"
        );
        metadata.type_name =
            golem_common::model::agent::AgentTypeName("OrdinaryLookingName".into());
        metadata.kind = golem_common::schema::agent::AgentTypeKind::HttpRouter;
        let result = TypeScriptBridgeGenerator::new_with_mode(metadata, path, false, mode);
        let router_id = "tooling-router-clients";
        let router_case = corpus["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|case| case["id"] == router_id)
            .unwrap();
        assert_eq!(
            result.is_ok(),
            router_case["expect"]["included"].as_bool().unwrap(),
            "{router_id}"
        );
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains("HTTP routers do not have ordinary agent clients")
        );
    }
}

pub(super) fn grep_tool_with_result_and_trailing_option(stdin_required: Option<bool>) -> Tool {
    let mut tool = grep_tool();
    let body = tool.commands.nodes[0].body.as_mut().unwrap();
    body.flags.clear();
    body.result.as_mut().unwrap().type_ = SchemaType::result(ResultSpec {
        ok: Some(Box::new(SchemaType::list(SchemaType::string()))),
        err: Some(Box::new(SchemaType::u32())),
    });
    body.stdin = stdin_required.map(|required| StreamSpec {
        doc: Default::default(),
        mime: vec![],
        required,
    });
    tool
}

#[test]
fn guest_tool_trailing_optional_fields_and_sdk_results_compile() {
    let package_name = tool_bridge_client_directory_name("grep");
    let dir = TempDir::new().unwrap();
    let package_dir = Utf8Path::from_path(dir.path()).unwrap().join(&package_name);
    TypeScriptToolBridgeGenerator::new(
        grep_tool_with_result_and_trailing_option(None),
        &package_dir,
        true,
    )
    .unwrap()
    .generate()
    .unwrap();
    let source_path = package_dir.join(format!("{package_name}.ts"));
    let source = std::fs::read_to_string(&source_path).unwrap();
    assert!(source.contains("max_count?: number)"), "{source}");
    assert!(
        source.contains("Promise<base.Result<string[], number>>"),
        "{source}"
    );
    assert!(source.contains("base.Result.ok("), "{source}");
    std::fs::write(
        &source_path,
        format!(
            "{source}\n\ndeclare const consumer: GrepClient;\nasync function exercise() {{\n  const found: base.Result<string[], number> = await consumer.grep(undefined, false, 'needle', []);\n  if (found.tag === 'ok') {{ const matches: string[] = found.val; void matches; }}\n}}\nvoid exercise;\n"
        ),
    )
    .unwrap();
    install_and_build(&package_dir);

    let dir = TempDir::new().unwrap();
    let package_dir = Utf8Path::from_path(dir.path()).unwrap().join(&package_name);
    TypeScriptToolBridgeGenerator::new(
        grep_tool_with_result_and_trailing_option(Some(true)),
        &package_dir,
        true,
    )
    .unwrap()
    .generate()
    .unwrap();
    let source = std::fs::read_to_string(package_dir.join(format!("{package_name}.ts"))).unwrap();
    assert!(
        source.contains("max_count: number | undefined, stdin: ToolInputStream)"),
        "{source}"
    );
}

fn kg_quantity() -> SchemaType {
    SchemaType::quantity(QuantitySpec {
        base_unit: "kg".to_string(),
        allowed_suffixes: vec!["kg".to_string(), "g".to_string()],
        min: None,
        max: None,
    })
}

fn rich_scalar_record() -> SchemaType {
    SchemaType::record(vec![
        named_field("bytes", SchemaType::list(SchemaType::u8())),
        named_field("fixed", SchemaType::fixed_list(SchemaType::u8(), 3)),
        named_field(
            "maybe-bytes",
            SchemaType::option(SchemaType::list(SchemaType::u8())),
        ),
        named_field("amount", kg_quantity()),
        named_field("note", SchemaType::text(TextRestrictions::default())),
        named_field("blob", SchemaType::binary(BinaryRestrictions::default())),
    ])
}

fn rich_scalar_methods() -> Vec<(&'static str, SchemaType)> {
    vec![
        ("echo-quantity", kg_quantity()),
        (
            "echo-text",
            SchemaType::text(TextRestrictions {
                languages: Some(vec!["en".into(), "de".into()]),
                ..Default::default()
            }),
        ),
        (
            "echo-binary",
            SchemaType::binary(BinaryRestrictions::default()),
        ),
        ("echo-bytes", SchemaType::list(SchemaType::u8())),
        ("echo-record", ref_to("RichRecord")),
    ]
}

fn rich_scalar_agent(name: &str) -> AgentTypeSchema {
    agent(
        name,
        "typescript",
        vec![],
        rich_scalar_methods()
            .into_iter()
            .map(|(name, typ)| method(name, vec![field("value", typ.clone())], Some(typ)))
            .collect(),
        vec![def("RichRecord", rich_scalar_record())],
        AgentMode::Durable,
    )
}

fn wire_graph(root: SchemaType) -> serde_json::Value {
    let root = match root {
        SchemaType::Ref { .. } => rich_scalar_record(),
        other => other,
    };
    serde_json::to_value(golem_common::schema::graph::SchemaGraph { defs: vec![], root }).unwrap()
}

fn run_node_script(package: &Utf8Path, file: &str, script: &str) {
    std::fs::write(package.join(file), script).unwrap();
    let output = std::process::Command::new("node")
        .arg(file)
        .current_dir(package)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "generated runtime test {file} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_quantity_text_binary_and_bytes_compile() {
    let dir = TempDir::new().unwrap();
    let target = Utf8Path::from_path(dir.path()).unwrap();
    let agent_type = rich_scalar_agent("RichGuestAgent");
    let package_dir = target.join(bridge_client_directory_name(
        &agent_type.type_name,
        BridgeMode::Guest,
    ));
    TypeScriptBridgeGenerator::new_with_mode(
        agent_type,
        &package_dir,
        true,
        TypeScriptBridgeMode::GuestWasmRpc,
    )
    .unwrap()
    .generate()
    .unwrap();
    let source =
        std::fs::read_to_string(package_dir.join("rich-guest-agent-guest-client.ts")).unwrap();
    for expected in [
        "amount: base.QuantityValue;",
        "note: { text: string; language?: string };",
        "blob: { bytes: Uint8Array; mimeType?: string };",
        "bytes: Uint8Array;",
        "fixed: Uint8Array;",
        "maybe_bytes?: Uint8Array;",
        "{ tag: 'quantity', value: ",
        "const __allowed: string[] = [\"kg\",\"g\"];",
        "{ tag: 'text', text: v.text, language: v.language }",
        "{ tag: 'binary', bytes: v.bytes, mimeType: v.mimeType }",
        "new Uint8Array(n.elements.map",
    ] {
        assert!(source.contains(expected), "missing {expected}:\n{source}");
    }
    std::fs::write(
        package_dir.join("test.ts"),
        r#"import { RichGuestAgent } from './rich-guest-agent-guest-client';
import type { bridge as sdkBridge } from '@golemcloud/golem-ts-sdk';
export async function usage(): Promise<void> {
  const client = await RichGuestAgent.upsert();
  const amount: sdkBridge.QuantityValue = await client.echo_quantity({ mantissa: 15n, scale: 1, unit: 'g' });
  const text: { text: string; language?: string } = await client.echo_text({ text: 'hallo', language: 'de' });
  const binary: { bytes: Uint8Array; mimeType?: string } = await client.echo_binary({ bytes: new Uint8Array([1]) });
  const bytes: Uint8Array = await client.echo_bytes(new Uint8Array([1, 2]));
  const record = await client.echo_record({
    bytes: new Uint8Array([1]), fixed: new Uint8Array([1, 2, 3]), amount, note: text, blob: binary,
  });
  const fixed: Uint8Array = record.fixed;
  // @ts-expect-error bare text is not a string
  await client.echo_text('hallo');
  // @ts-expect-error quantity mantissa is a bigint
  await client.echo_quantity({ mantissa: 15, scale: 1, unit: 'g' });
  void [bytes, fixed];
}
"#,
    )
    .unwrap();
    install_and_build(&package_dir);
}

#[test]
fn external_quantity_text_binary_and_bytes_round_trip() {
    let dir = TempDir::new().unwrap();
    let target = Utf8Path::from_path(dir.path()).unwrap();
    generate_and_compile(rich_scalar_agent("RichExternalAgent"), target);
    let package = generated_package_dir(target, "rich-external-agent");
    let source = std::fs::read_to_string(package.join("rich-external-agent-client.ts")).unwrap();
    for expected in [
        "amount: base.QuantityValue;",
        "note: base.AgentText;",
        "blob: base.AgentBinary;",
        "maybe_bytes?: Uint8Array;",
        "const __allowed: string[] = [\"kg\",\"g\"];",
    ] {
        assert!(source.contains(expected), "missing {expected}:\n{source}");
    }
    let graphs = serde_json::Value::Object(
        rich_scalar_methods()
            .into_iter()
            .map(|(name, typ)| (name.to_string(), wire_graph(typ)))
            .collect(),
    );
    run_node_script(
        &package,
        "round-trip.mjs",
        &format!(
            r#"import assert from 'node:assert/strict';
import http from 'node:http';
import {{ RichExternalAgent, configure }} from './rich-external-agent-client.js';

const graphs = {graphs};
let override = undefined;
const server = http.createServer((req, res) => {{
  let body = '';
  req.on('data', (chunk) => (body += chunk));
  req.on('end', () => {{
    if (req.url !== '/v1/runtime/envs/env-id/agent-types/RichExternalAgent/invoke') {{
    res.setHeader('Content-Type', 'application/json');
    if (req.url === '/v1/me/token') return res.end(JSON.stringify({{ accountId: 'account' }}));
    if (req.url.startsWith('/v1/me/visible-environments?')) return res.end(JSON.stringify({{ values: [
      {{ account: {{ id: 'account' }}, application: {{ name: 'app' }}, environment: {{ id: 'env-id', name: 'env' }} }},
    ] }}));
    res.statusCode = 404;
    res.end('{{}}');
      return;
    }}
    const request = JSON.parse(body);
    assert.deepEqual(request.parameters, {{ kind: 'record', value: {{ fields: [] }} }});
    assert.equal(request.agentId, undefined);
    const value = override ?? request.methodParameters.value.fields[0];
    override = undefined;
    res.setHeader('Content-Type', 'application/json');
    res.end(JSON.stringify({{
      agentId: '00000000-0000-0000-0000-000000000001', idempotencyKey: '00000000-0000-0000-0000-000000000002',
      result: {{ graph: graphs[request.method], value }},
    }}));
  }});
}});
await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
configure({{
  server: {{ type: 'custom', url: `http://127.0.0.1:${{server.address().port}}`, token: 'test' }},
  application: 'app', environment: 'env',
}});
const remote = RichExternalAgent.upsert();

const amount = {{ mantissa: 15n, scale: 1, unit: 'g' }};
assert.deepEqual(await remote.echo_quantity(amount), amount);
await assert.rejects(remote.echo_quantity({{ mantissa: 1n, scale: 0, unit: 'lb' }}), /unit/);
override = {{ kind: 'quantity', value: {{ mantissa: '1', scale: 0, unit: 'lb' }} }};
await assert.rejects(remote.echo_quantity(amount), /unit/);

assert.deepEqual(await remote.echo_text({{ text: 'hallo', language: 'de' }}), {{ text: 'hallo', language: 'de' }});
assert.deepEqual(await remote.echo_text({{ text: 'plain' }}), {{ text: 'plain' }});

const binary = await remote.echo_binary({{ bytes: new Uint8Array([1, 2, 255]), mimeType: 'image/png' }});
assert.ok(binary.bytes instanceof Uint8Array);
assert.deepEqual([...binary.bytes], [1, 2, 255]);
assert.equal(binary.mimeType, 'image/png');

const bytes = await remote.echo_bytes(new Uint8Array([3, 4]));
assert.ok(bytes instanceof Uint8Array);
assert.deepEqual([...bytes], [3, 4]);

const record = await remote.echo_record({{
  bytes: new Uint8Array([5]), fixed: new Uint8Array([6, 7, 8]), maybe_bytes: new Uint8Array([9]),
  amount, note: {{ text: 'note' }}, blob: {{ bytes: new Uint8Array([10]) }},
}});
for (const key of ['bytes', 'fixed', 'maybe_bytes']) assert.ok(record[key] instanceof Uint8Array, key);
assert.deepEqual([...record.fixed], [6, 7, 8]);
assert.deepEqual([...record.maybe_bytes], [9]);
assert.deepEqual(record.amount, amount);
assert.deepEqual(record.note, {{ text: 'note' }});
assert.deepEqual([...record.blob.bytes], [10]);
server.close();
"#
        ),
    );
}

#[test]
fn external_get_by_id_checks_the_agent_and_pins_its_fingerprint() {
    let dir = TempDir::new().unwrap();
    let target = Utf8Path::from_path(dir.path()).unwrap();
    generate_and_compile(
        agent(
            "ByIdExternalAgent",
            "typescript",
            vec![field("name", SchemaType::string())],
            vec![method(
                "echo",
                vec![field("value", SchemaType::string())],
                Some(SchemaType::string()),
            )],
            vec![],
            AgentMode::Durable,
        ),
        target,
    );
    let package = generated_package_dir(target, "by-id-external-agent");
    let source = std::fs::read_to_string(package.join("by-id-external-agent-client.ts")).unwrap();
    assert!(source.contains("static async getById(agentId: base.AgentId)"));
    assert!(source.contains("await base.getAgent("), "{source}");
    let graph = wire_graph(SchemaType::string());
    run_node_script(
        &package,
        "get-by-id.mjs",
        &format!(
            r#"import assert from 'node:assert/strict';
import http from 'node:http';
import {{ ByIdExternalAgent, configure }} from './by-id-external-agent-client.js';

const KNOWN = '00000000-0000-8000-8000-000000000001';
const OTHER_TYPE = '00000000-0000-8000-8000-000000000002';
const UNKNOWN = '00000000-0000-8000-8000-000000000003';
const FINGERPRINT = '00000000-0000-4000-8000-00000000f001';
const metadata = (agentId, agentTypeName) => ({{
  agentId, ownerKind: 'agent', agentTypeName, environmentId: 'env-id', fingerprint: FINGERPRINT,
}});
const invocations = [];
const server = http.createServer((req, res) => {{
  let body = '';
  req.on('data', (chunk) => (body += chunk));
  req.on('end', () => {{
    res.setHeader('Content-Type', 'application/json');
    if (req.url === '/v1/me/token') return res.end(JSON.stringify({{ accountId: 'account' }}));
    if (req.url.startsWith('/v1/me/visible-environments?')) return res.end(JSON.stringify({{ values: [
      {{ account: {{ id: 'account' }}, application: {{ name: 'app' }}, environment: {{ id: 'env-id', name: 'env' }} }},
    ] }}));
    if (req.method === 'GET' && req.url === `/v1/runtime/envs/env-id/agents/${{KNOWN}}`)
      return res.end(JSON.stringify(metadata(KNOWN, 'ByIdExternalAgent')));
    if (req.method === 'GET' && req.url === `/v1/runtime/envs/env-id/agents/${{OTHER_TYPE}}`)
      return res.end(JSON.stringify(metadata(OTHER_TYPE, 'OtherAgent')));
    if (req.method === 'POST' && req.url === '/v1/runtime/envs/env-id/agent-types/ByIdExternalAgent/invoke') {{
      const request = JSON.parse(body);
      invocations.push(request);
      return res.end(JSON.stringify({{
        agentId: KNOWN, idempotencyKey: '00000000-0000-0000-0000-000000000002',
        result: {{ graph: {graph}, value: request.methodParameters.value.fields[0] }},
      }}));
    }}
    res.statusCode = 404;
    res.end(JSON.stringify({{ code: 'AGENT_NOT_FOUND', error: 'agent not found' }}));
  }});
}});
await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
configure({{
  server: {{ type: 'custom', url: `http://127.0.0.1:${{server.address().port}}`, token: 'test' }},
  application: 'app', environment: 'env',
}});
try {{
  for (const agentId of [UNKNOWN, OTHER_TYPE])
    await assert.rejects(ByIdExternalAgent.getById(agentId), {{
      name: 'GolemServiceError',
      operation: 'getAgent',
      status: 404,
    }});
  const found = await ByIdExternalAgent.getById(KNOWN);
  assert.equal(await found.agentId(), KNOWN);
  assert.equal(await found.echo('hello'), 'hello');
  assert.equal(invocations.length, 1);
  assert.equal(invocations[0].agentId, KNOWN);
  assert.equal(invocations[0].parameters, undefined);
  assert.equal(invocations[0].expectedFingerprint, FINGERPRINT);
}} finally {{
  server.close();
}}
"#
        ),
    );
}

#[test]
fn external_streaming_methods_decode_bytes_quantities_text_and_binary() {
    let dir = TempDir::new().unwrap();
    let target = Utf8Path::from_path(dir.path()).unwrap();
    generate_and_compile(
        agent(
            "RichStreamAgent",
            "typescript",
            vec![],
            vec![method(
                "exchange",
                vec![
                    field("input", SchemaType::stream(Some(SchemaType::u8()))),
                    field("value", ref_to("RichRecord")),
                ],
                Some(ref_to("RichRecord")),
            )],
            vec![def("RichRecord", rich_scalar_record())],
            AgentMode::Durable,
        ),
        target,
    );
    let package = generated_package_dir(target, "rich-stream-agent");
    assert!(
        std::process::Command::new("npm")
            .args(["install", "--no-save", "ws"])
            .current_dir(&package)
            .status()
            .unwrap()
            .success()
    );
    let graph = wire_graph(rich_scalar_record());
    run_node_script(
        &package,
        "stream-round-trip.mjs",
        &format!(
            r#"import assert from 'node:assert/strict';
import http from 'node:http';
import {{ WebSocketServer }} from 'ws';
import {{ agentStream }} from '@golemcloud/golem-ts-bridge';
import {{ RichStreamAgent, configure }} from './rich-stream-agent-client.js';

const graph = {graph};
let override = undefined;
const server = http.createServer((req, res) => {{
  res.setHeader('Content-Type', 'application/json');
  if (req.url === '/v1/me/token') return res.end(JSON.stringify({{ accountId: 'account' }}));
  if (req.url.startsWith('/v1/me/visible-environments?')) return res.end(JSON.stringify({{ values: [
    {{ account: {{ id: 'account' }}, application: {{ name: 'app' }}, environment: {{ id: 'env-id', name: 'env' }} }},
  ] }}));
  res.statusCode = 404;
  res.end('{{}}');
}});
const wss = new WebSocketServer({{ server, path: '/v1/runtime/envs/env-id/invoke-agent-session' }});
await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
const provisionalRef = (value) => {{
  if (value && typeof value === 'object') {{
    if (typeof value.provisionalRef === 'string') return value.provisionalRef;
    for (const nested of Object.values(value)) {{
      const found = provisionalRef(nested);
      if (found) return found;
    }}
  }}
}};
wss.on('connection', (socket) => socket.once('message', (raw) => {{
  const start = JSON.parse(raw);
  socket.send(JSON.stringify({{
    version: 1, type: 'invocationAccepted', attemptId: start.attemptId,
    agentId: '00000000-0000-0000-0000-000000000001',
    idempotencyKey: '00000000-0000-0000-0000-000000000002', sessionToken: 'session',
    mappings: [{{
      channel: 1, direction: 'input', streamToken: 'input', provisionalRef: provisionalRef(start.methodParameters),
      inputHighWater: {{ sequence: '0', terminal: false }},
    }}],
  }}));
  const value = override ?? start.methodParameters.value.fields[1];
  override = undefined;
  socket.send(JSON.stringify({{
    version: 1, type: 'invocationResult', mappings: [], result: {{ kind: 'value', graph, value }},
  }}));
  socket.send(JSON.stringify({{ version: 1, type: 'invocationFinished', outcome: {{ kind: 'success' }} }}));
}}));
configure({{
  server: {{ type: 'custom', url: `http://127.0.0.1:${{server.address().port}}`, token: 'test' }},
  application: 'app', environment: 'env',
}});
const constructorValue = {{ kind: 'record', value: {{ fields: [] }} }};
const remote = new RichStreamAgent(constructorValue, undefined, constructorValue);
const amount = {{ mantissa: -25n, scale: 2, unit: 'kg' }};
const input = {{
  bytes: new Uint8Array([1, 2]), fixed: new Uint8Array([3, 4, 5]), maybe_bytes: new Uint8Array([6]),
  amount, note: {{ text: 'hallo', language: 'de' }}, blob: {{ bytes: new Uint8Array([7]), mimeType: 'text/plain' }},
}};
const output = await remote.exchange(agentStream((async function* () {{}})()), input);
for (const key of ['bytes', 'fixed', 'maybe_bytes']) assert.ok(output[key] instanceof Uint8Array, key);
assert.deepEqual([...output.bytes], [1, 2]);
assert.deepEqual([...output.fixed], [3, 4, 5]);
assert.deepEqual([...output.maybe_bytes], [6]);
assert.deepEqual(output.amount, amount);
assert.equal(output.note.text, 'hallo');
assert.equal(output.note.language, 'de');
assert.ok(output.blob.bytes instanceof Uint8Array);
assert.deepEqual([...output.blob.bytes], [7]);
assert.equal(output.blob.mimeType, 'text/plain');
await assert.rejects(
  remote.exchange(agentStream((async function* () {{}})()), {{ ...input, amount: {{ mantissa: 1n, scale: 0, unit: 'lb' }} }}),
  /unit/,
);
for (const client of wss.clients) client.terminate();
await new Promise((resolve) => wss.close(resolve));
await new Promise((resolve) => server.close(resolve));
"#
        ),
    );
}

fn time_record() -> SchemaType {
    SchemaType::record(vec![
        named_field("at", SchemaType::datetime()),
        named_field("maybe-at", SchemaType::option(SchemaType::datetime())),
        named_field("history", SchemaType::list(SchemaType::datetime())),
        named_field("timeout", SchemaType::duration()),
        named_field(
            "file",
            SchemaType::path(PathSpec {
                direction: PathDirection::InOut,
                kind: PathKind::Any,
                allowed_mime_types: None,
                allowed_extensions: None,
            }),
        ),
        named_field("link", SchemaType::url(UrlRestrictions::default())),
    ])
}

fn time_methods() -> Vec<(&'static str, SchemaType)> {
    vec![
        ("echo-datetime", SchemaType::datetime()),
        ("echo-duration", SchemaType::duration()),
        (
            "echo-path",
            SchemaType::path(PathSpec {
                direction: PathDirection::InOut,
                kind: PathKind::Any,
                allowed_mime_types: None,
                allowed_extensions: None,
            }),
        ),
        ("echo-url", SchemaType::url(UrlRestrictions::default())),
        ("echo-record", ref_to("TimeRecord")),
    ]
}

fn time_agent(name: &str) -> AgentTypeSchema {
    agent(
        name,
        "typescript",
        vec![field("since", SchemaType::datetime())],
        time_methods()
            .into_iter()
            .map(|(name, typ)| method(name, vec![field("value", typ.clone())], Some(typ)))
            .collect(),
        vec![def("TimeRecord", time_record())],
        AgentMode::Durable,
    )
}

#[test]
fn guest_datetime_duration_path_and_url_use_sdk_types_and_compile() {
    let dir = TempDir::new().unwrap();
    let target = Utf8Path::from_path(dir.path()).unwrap();
    let agent_type = time_agent("TimeGuestAgent");
    let package_dir = target.join(bridge_client_directory_name(
        &agent_type.type_name,
        BridgeMode::Guest,
    ));
    TypeScriptBridgeGenerator::new_with_mode(
        agent_type,
        &package_dir,
        true,
        TypeScriptBridgeMode::GuestWasmRpc,
    )
    .unwrap()
    .generate()
    .unwrap();
    let source =
        std::fs::read_to_string(package_dir.join("time-guest-agent-guest-client.ts")).unwrap();
    for expected in [
        "at: base.Datetime;",
        "maybe_at?: base.Datetime;",
        "history: base.Datetime[];",
        "timeout: bigint;",
        "file: string;",
        "link: string;",
        "{ tag: 'datetime', value: ",
        "n.value as base.Datetime",
        "{ tag: 'duration', nanoseconds: ",
        "{ tag: 'path', value: ",
        "{ tag: 'url', value: ",
    ] {
        assert!(source.contains(expected), "missing {expected}:\n{source}");
    }
    std::fs::write(
        package_dir.join("test.ts"),
        r#"import { TimeGuestAgent } from './time-guest-agent-guest-client';
import { Datetime, bridge as sdkBridge } from '@golemcloud/golem-ts-sdk';
export async function usage(): Promise<void> {
  const since: Datetime = Datetime.parse('2024-02-29T12:34:56.12+02:00');
  const client = await TimeGuestAgent.upsert(since);
  const at: sdkBridge.Datetime = await client.echo_datetime(Datetime.fromDate(new Date()));
  const date: Date = Datetime.toDate(at);
  const text: string = Datetime.toISOString(at);
  const timeout: bigint = await client.echo_duration(1_500_000_000n);
  const file: string = await client.echo_path('/data/file.txt');
  const link: string = await client.echo_url('https://example.com/file');
  const record = await client.echo_record({ at, history: [at], timeout, file, link });
  const maybe: Datetime | undefined = record.maybe_at;
  await client.echo_datetime({ seconds: 0n, nanoseconds: 0 });
  // @ts-expect-error datetime is not a string
  await client.echo_datetime('2024-02-29T12:34:56Z');
  // @ts-expect-error datetime is not a Date
  await client.echo_datetime(new Date());
  // @ts-expect-error duration is bigint nanoseconds
  await client.echo_duration(1.5);
  void [date, text, maybe];
}
"#,
    )
    .unwrap();
    install_and_build(&package_dir);
}

#[test]
fn external_datetime_duration_path_and_url_round_trip_in_canonical_form() {
    let dir = TempDir::new().unwrap();
    let target = Utf8Path::from_path(dir.path()).unwrap();
    generate_and_compile(time_agent("TimeExternalAgent"), target);
    let package = generated_package_dir(target, "time-external-agent");
    let source = std::fs::read_to_string(package.join("time-external-agent-client.ts")).unwrap();
    for expected in [
        "at: base.Datetime;",
        "maybe_at?: base.Datetime;",
        "history: base.Datetime[];",
        "timeout: bigint;",
        "file: string;",
        "link: string;",
        "base.Datetime.toISOString(",
        "base.Datetime.parse(",
    ] {
        assert!(source.contains(expected), "missing {expected}:\n{source}");
    }
    let graphs = serde_json::Value::Object(
        time_methods()
            .into_iter()
            .map(|(name, typ)| {
                let root = match typ {
                    SchemaType::Ref { .. } => time_record(),
                    other => other,
                };
                (
                    name.to_string(),
                    serde_json::to_value(golem_common::schema::graph::SchemaGraph {
                        defs: vec![],
                        root,
                    })
                    .unwrap(),
                )
            })
            .collect(),
    );
    run_node_script(
        &package,
        "round-trip.mjs",
        &format!(
            r#"import assert from 'node:assert/strict';
import http from 'node:http';
import {{ Datetime }} from '@golemcloud/golem-ts-bridge';
import {{ TimeExternalAgent, configure }} from './time-external-agent-client.js';

const graphs = {graphs};
let override = undefined;
let sent = undefined;
const server = http.createServer((req, res) => {{
  let body = '';
  req.on('data', (chunk) => (body += chunk));
  req.on('end', () => {{
    if (req.url !== '/v1/runtime/envs/env-id/agent-types/TimeExternalAgent/invoke') {{
    res.setHeader('Content-Type', 'application/json');
    if (req.url === '/v1/me/token') return res.end(JSON.stringify({{ accountId: 'account' }}));
    if (req.url.startsWith('/v1/me/visible-environments?')) return res.end(JSON.stringify({{ values: [
      {{ account: {{ id: 'account' }}, application: {{ name: 'app' }}, environment: {{ id: 'env-id', name: 'env' }} }},
    ] }}));
    res.statusCode = 404;
    res.end('{{}}');
      return;
    }}
    const request = JSON.parse(body);
    sent = request.methodParameters.value.fields[0];
    const value = override ?? sent;
    override = undefined;
    res.setHeader('Content-Type', 'application/json');
    res.end(JSON.stringify({{
      agentId: '00000000-0000-0000-0000-000000000001', idempotencyKey: '00000000-0000-0000-0000-000000000002',
      result: {{ graph: graphs[request.method], value }},
    }}));
  }});
}});
await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
configure({{
  server: {{ type: 'custom', url: `http://127.0.0.1:${{server.address().port}}`, token: 'test' }},
  application: 'app', environment: 'env',
}});
const remote = TimeExternalAgent.upsert(Datetime.parse('2024-02-29T12:34:56.12+02:00'));

const at = Datetime.parse('2024-03-01T01:04:56.120+02:30');
assert.deepEqual(await remote.echo_datetime(at), at);
assert.deepEqual(sent, {{ kind: 'datetime', value: {{ value: '2024-02-29T22:34:56.12Z' }} }});
const whole = {{ seconds: 0n, nanoseconds: 0 }};
assert.deepEqual(await remote.echo_datetime(whole), whole);
assert.deepEqual(sent, {{ kind: 'datetime', value: {{ value: '1970-01-01T00:00:00Z' }} }});
override = {{ kind: 'datetime', value: {{ value: '9999-12-31T23:59:59.999999999Z' }} }};
assert.deepEqual(await remote.echo_datetime(at), {{ seconds: 253402300799n, nanoseconds: 999999999 }});
override = {{ kind: 'datetime', value: {{ value: '0000-01-01T00:00:00.000000000Z' }} }};
assert.deepEqual(await remote.echo_datetime(at), {{ seconds: -62167219200n, nanoseconds: 0 }});
await assert.rejects(
  remote.echo_datetime({{ seconds: 253402300800n, nanoseconds: 0 }}),
  /outside the years 0000\.\.9999/,
);
await assert.rejects(
  remote.echo_datetime({{ seconds: -62167219201n, nanoseconds: 0 }}),
  /outside the years 0000\.\.9999/,
);
await assert.rejects(remote.echo_datetime({{ seconds: 0n, nanoseconds: 1e9 }}), /nanoseconds/);
override = {{ kind: 'datetime', value: {{ value: '2023-02-29T00:00:00Z' }} }};
await assert.rejects(remote.echo_datetime(at));

assert.equal(await remote.echo_duration(-1_500_000_000n), -1_500_000_000n);
assert.deepEqual(sent, {{ kind: 'duration', value: {{ nanoseconds: '-1500000000' }} }});
const maxDuration = (1n << 63n) - 1n;
assert.equal(await remote.echo_duration(maxDuration), maxDuration);
assert.deepEqual(sent, {{ kind: 'duration', value: {{ nanoseconds: maxDuration.toString() }} }});

assert.equal(await remote.echo_path('/data/file.txt'), '/data/file.txt');
assert.deepEqual(sent, {{ kind: 'path', value: {{ path: '/data/file.txt' }} }});
assert.equal(await remote.echo_url('https://example.com/a?b=c'), 'https://example.com/a?b=c');
assert.deepEqual(sent, {{ kind: 'url', value: {{ url: 'https://example.com/a?b=c' }} }});

const record = {{
  at, maybe_at: whole, history: [whole, at], timeout: 5n, file: 'notes.txt', link: 'https://example.com',
}};
assert.deepEqual(await remote.echo_record(record), record);
assert.deepEqual(sent.value.fields[0], {{ kind: 'datetime', value: {{ value: '2024-02-29T22:34:56.12Z' }} }});
assert.deepEqual(sent.value.fields[2].value.elements[0], {{ kind: 'datetime', value: {{ value: '1970-01-01T00:00:00Z' }} }});
const {{ maybe_at, ...withoutMaybe }} = record;
assert.deepEqual(await remote.echo_record(withoutMaybe), {{ ...withoutMaybe, maybe_at: undefined }});
server.close();
"#
        ),
    );
}
