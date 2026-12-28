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

//! Go bridge generation, checked with the Go toolchain itself.
//!
//! Every generated client is put through three checks, each catching what the
//! others cannot:
//!
//! - `gofmt -l` must print nothing, which is how a generated file is told apart
//!   from an edited one;
//! - `go vet` must pass, for wasip1 for a guest client and natively for an
//!   external one — the targets each is built for;
//! - a native `go test` round-trips a value of every generated type. For a guest
//!   client that goes through the SDK's own codec, which records a malformed
//!   registration — a variant case that does not implement its interface, an
//!   enum over the wrong kind — as a definition error at run time, where neither
//!   of the other checks looks. For an external client it goes through the
//!   generated conversions and the REST wire form, and the client itself is
//!   driven against a recording server.
//!
//! The toolchain is the one the CLI builds Go components with, resolved through
//! `ensure_go_toolchain` rather than whatever `go` is on PATH, which can be older
//! than the generated code needs. Go's build and module caches are safe for
//! concurrent use, so the suite runs in parallel.

use crate::bridge_gen::fixtures::{
    agent, def, field, local_config, method, multimodal, named_field, ref_to, variant_case,
};
use crate::bridge_gen::scala::{command_node, doc, grep_tool, option, positional, tool_body};
use camino::{Utf8Path, Utf8PathBuf};
use golem_cli::app::build::go_toolchain::{GoToolchain, ensure_go_toolchain};
use golem_cli::bridge_gen::BridgeGenerator;
use golem_cli::bridge_gen::go::tool::GoToolBridgeGenerator;
use golem_cli::bridge_gen::go::{GoBridgeGenerator, GoBridgeMode};
use golem_cli::model::app::ApplicationConfig;
use golem_cli::sdk_overrides::workspace_root;
use golem_common::model::agent::{AgentConfigSource, AgentMode, CorsOptions, HttpMountDetails};
use golem_common::schema::agent::AgentConfigDeclarationSchema;
use golem_common::schema::schema_type::{
    DiscriminatorRule, NumericBound, NumericRestrictions, PathDirection, PathKind, PathSpec,
    PermissionCardSpec, QuantitySpec, ResultSpec, TextRestrictions, UnionBranch, UnionSpec,
};
use golem_common::schema::schema_value::SchemaValue;
use golem_common::schema::tool::{
    CommandBody, CommandIndex, DuplicateKeyPolicy, ErrorCase, ErrorKind, Formatter, OptionShape,
    OptionSpec, Positional, Positionals, RepeatableListShape, RepeatableMapShape, Repetition,
    ResultSpec as ToolResultSpec, StreamSpec, Tool,
};
use golem_common::schema::{AgentTypeSchema, Role, SchemaType};
use golem_schema::http::FileMapping;
use std::process::Command;
use tempfile::TempDir;
use test_r::{test, test_dep};

/// The Go toolchain and the caches every check shares.
pub struct GoEnv {
    toolchain: GoToolchain,
    cache_dir: Utf8PathBuf,
}

impl GoEnv {
    fn command(&self, dir: &Utf8Path, args: &[&str]) -> Command {
        let mut cmd = Command::new(&self.toolchain.go);
        cmd.args(args)
            .current_dir(dir)
            // The pinned toolchain, and nothing else: GOTOOLCHAIN=auto would
            // re-exec whatever a go directive asks for.
            .env("GOTOOLCHAIN", "local")
            .env("GOCACHE", self.cache_dir.join("build"))
            .env("GOMODCACHE", self.cache_dir.join("mod"))
            // The module cache lives under target/; keep it writable so it can be removed.
            .env("GOFLAGS", "-mod=mod -modcacherw");
        cmd
    }

    fn gofmt(&self) -> std::path::PathBuf {
        self.toolchain.bin_dir.join("gofmt")
    }
}

#[test_dep]
async fn go_env() -> GoEnv {
    let toolchain = ensure_go_toolchain(&ApplicationConfig {
        offline: false,
        dev_mode: false,
        should_colorize: false,
        enable_wasmtime_fs_cache: false,
    })
    .await
    .expect("the Golem Go toolchain");
    let root = workspace_root().expect("the workspace root");
    let cache_dir = Utf8PathBuf::from_path_buf(root.join("target/shared_bridge_tests/go"))
        .expect("a UTF-8 cache path");
    std::fs::create_dir_all(&cache_dir).expect("the shared Go cache directory");
    GoEnv {
        toolchain,
        cache_dir,
    }
}

/// A generated client, in its own temporary module.
struct GeneratedGo {
    dir: TempDir,
}

impl GeneratedGo {
    fn guest(env: &GoEnv, agent_type: AgentTypeSchema) -> Self {
        let dir = TempDir::new().unwrap();
        let target = Utf8Path::from_path(dir.path()).unwrap();
        let mut generator =
            GoBridgeGenerator::new_with_mode(agent_type, target, GoBridgeMode::GuestWasmRpc)
                .expect("a generator");
        generator.generate().expect("generation");
        let generated = Self { dir };
        generated.point_at_the_workspace_sdk();
        generated.run(env, &["mod", "tidy"]);
        generated
    }

    fn tool(env: &GoEnv, tool: Tool) -> Self {
        let dir = TempDir::new().unwrap();
        let target = Utf8Path::from_path(dir.path()).unwrap();
        GoToolBridgeGenerator::new(tool, target, true)
            .expect("a generator")
            .generate()
            .expect("generation");
        let generated = Self { dir };
        generated.point_at_the_workspace_sdk();
        generated.run(env, &["mod", "tidy"]);
        generated
    }

    fn external(env: &GoEnv, agent_type: AgentTypeSchema) -> Self {
        let dir = TempDir::new().unwrap();
        let target = Utf8Path::from_path(dir.path()).unwrap();
        let mut generator =
            GoBridgeGenerator::new_with_mode(agent_type, target, GoBridgeMode::ExternalRest)
                .expect("a generator");
        generator.generate().expect("generation");
        let generated = Self { dir };
        generated.point_at_the_workspace_sdk();
        generated.run(env, &["mod", "tidy"]);
        generated
    }

    fn package(&self) -> String {
        self.read("client.go")
            .lines()
            .find_map(|l| l.strip_prefix("package ").map(str::to_string))
            .expect("a package clause")
    }

    fn path(&self) -> &Utf8Path {
        Utf8Path::from_path(self.dir.path()).unwrap()
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.path().join(file)).unwrap()
    }

    /// Resolves the SDK from this checkout, as a consuming component's go.mod
    /// would: a replace in the client's own go.mod is ignored once it is a
    /// dependency, but it is what lets the client build on its own here.
    fn point_at_the_workspace_sdk(&self) {
        let root = workspace_root().unwrap();
        let go_mod = self.path().join("go.mod");
        let mut content = std::fs::read_to_string(&go_mod).unwrap();
        for (module, dir) in [
            ("github.com/golemcloud/golem/sdks/go/golem", "sdks/go/golem"),
            ("github.com/golemcloud/golem/sdks/go/core", "sdks/go/core"),
            (
                "github.com/golemcloud/golem/sdks/go/bridge",
                "sdks/go/bridge",
            ),
        ] {
            if !content.contains(module) || content.contains(&format!("replace {module} =>")) {
                continue;
            }
            content.push_str(&format!(
                "\nreplace {module} => {}\n",
                root.join(dir).display()
            ));
        }
        std::fs::write(&go_mod, content).unwrap();
    }

    fn run(&self, env: &GoEnv, args: &[&str]) -> String {
        self.run_with(env, args, &[])
    }

    fn run_with(&self, env: &GoEnv, args: &[&str], vars: &[(&str, &str)]) -> String {
        let mut cmd = env.command(self.path(), args);
        for (key, value) in vars {
            cmd.env(key, value);
        }
        let output = cmd.output().expect("the go command runs");
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        assert!(
            output.status.success(),
            "go {} failed in {}:\n{stdout}\n{stderr}",
            args.join(" "),
            self.path()
        );
        stdout
    }

    /// Fails with gofmt's own diff, so a failure shows what to change in the
    /// generator rather than just which file drifted.
    fn assert_gofmt_clean(&self, env: &GoEnv) {
        let output = Command::new(env.gofmt())
            .args(["-d", "."])
            .current_dir(self.path())
            .output()
            .expect("gofmt runs");
        let diff = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && diff.trim().is_empty(),
            "gofmt would rewrite the generated code:\n{diff}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn assert_vets_for_wasip1(&self, env: &GoEnv) {
        self.run_with(
            env,
            &["vet", "./..."],
            &[("GOOS", "wasip1"), ("GOARCH", "wasm")],
        );
    }

    fn assert_vets_natively(&self, env: &GoEnv) {
        self.run(env, &["vet", "./..."]);
    }

    /// Drops a test into the generated package and runs it natively.
    fn run_native_test(&self, env: &GoEnv, source: &str) {
        std::fs::write(self.path().join("zz_generated_check_test.go"), source).unwrap();
        self.run(env, &["test", "./..."]);
    }
}

fn counter_agent() -> AgentTypeSchema {
    agent(
        "CounterAgent",
        "rust",
        vec![field("name", SchemaType::string())],
        vec![
            method("increment", vec![], Some(SchemaType::f64())),
            method("add", vec![field("by", SchemaType::u32())], None),
        ],
        vec![],
        AgentMode::Durable,
    )
}

/// Every schema type the Go bridge spells, each reached from a method so it
/// lands in the generated package.
fn kitchen_sink_agent() -> AgentTypeSchema {
    let order = SchemaType::record(vec![
        named_field("order-id", SchemaType::string()),
        named_field("placed-at", SchemaType::datetime()),
        named_field(
            "tags",
            SchemaType::map(SchemaType::string(), SchemaType::u32()),
        ),
        named_field("lines", SchemaType::list(SchemaType::s64())),
        named_field("digest", SchemaType::fixed_list(SchemaType::u8(), 4)),
    ]);
    let status = SchemaType::r#enum(vec!["pending".into(), "in-transit".into()]);
    let perms = SchemaType::flags(vec!["read".into(), "write-all".into()]);
    let event = SchemaType::variant(vec![
        variant_case("at", Some(SchemaType::datetime())),
        variant_case("note", Some(SchemaType::text(Default::default()))),
        variant_case("maybe", Some(SchemaType::option(SchemaType::string()))),
        variant_case("status", Some(ref_to("shop.Status"))),
        variant_case("cleared", None),
    ]);
    let handle = SchemaType::union(UnionSpec {
        branches: vec![
            UnionBranch {
                tag: "user".into(),
                body: SchemaType::string(),
                discriminator: DiscriminatorRule::Prefix { prefix: "@".into() },
                metadata: Default::default(),
            },
            UnionBranch {
                tag: "team".into(),
                body: SchemaType::string(),
                discriminator: DiscriminatorRule::Prefix { prefix: "#".into() },
                metadata: Default::default(),
            },
        ],
    });
    agent(
        "KitchenSink",
        "rust",
        vec![field("tenant", SchemaType::string())],
        vec![
            method(
                "place",
                vec![field("order", ref_to("shop.Order"))],
                Some(ref_to("shop.Status")),
            ),
            method("grant", vec![field("perms", ref_to("shop.Perms"))], None),
            method(
                "record",
                vec![field("event", ref_to("shop.Event"))],
                Some(SchemaType::bool()),
            ),
            method(
                "resolve",
                vec![field("handle", ref_to("shop.Handle"))],
                Some(SchemaType::string()),
            ),
            method(
                "summarise",
                vec![
                    field("since", SchemaType::duration()),
                    field(
                        "pair",
                        SchemaType::tuple(vec![SchemaType::string(), SchemaType::char()]),
                    ),
                ],
                Some(SchemaType::result(ResultSpec {
                    ok: Some(Box::new(SchemaType::u64())),
                    err: Some(Box::new(SchemaType::string())),
                })),
            ),
        ],
        vec![
            def("shop.Order", order),
            def("shop.Status", status),
            def("shop.Perms", perms),
            def("shop.Event", event),
            def("shop.Handle", handle),
        ],
        AgentMode::Durable,
    )
}

#[test_dep(tagged_as = "go_guest_counter")]
fn go_guest_counter(env: &GoEnv) -> GeneratedGo {
    GeneratedGo::guest(env, counter_agent())
}

#[test]
fn native_json_clients_compile_in_both_modes(env: &GoEnv) {
    let agent = crate::bridge_gen::fixtures::json_agent("go");
    for generated in [
        GeneratedGo::guest(env, agent.clone()),
        GeneratedGo::external(env, agent),
    ] {
        generated.assert_gofmt_clean(env);
        generated.run(env, &["test", "./..."]);
    }
}

#[test]
fn a2a_handler_clients_compile_in_both_modes(env: &GoEnv) {
    let agent = crate::bridge_gen::fixtures::a2a_handler_agent("go");
    for generated in [
        GeneratedGo::guest(env, agent.clone()),
        GeneratedGo::external(env, agent),
    ] {
        generated.assert_gofmt_clean(env);
        generated.run(env, &["vet", "./..."]);
    }
}

#[test_dep(tagged_as = "go_guest_kitchen_sink")]
fn go_guest_kitchen_sink(env: &GoEnv) -> GeneratedGo {
    GeneratedGo::guest(env, kitchen_sink_agent())
}

#[test]
fn go_guest_counter_is_gofmt_clean_and_vets(
    env: &GoEnv,
    #[tagged_as("go_guest_counter")] generated: &GeneratedGo,
) {
    generated.assert_gofmt_clean(env);
    generated.assert_vets_for_wasip1(env);
}

#[test]
fn go_guest_counter_has_a_typed_client(#[tagged_as("go_guest_counter")] generated: &GeneratedGo) {
    let client = generated.read("client.go");
    assert!(
        client.contains("type CounterAgentID struct {\n\tName string\n}"),
        "{client}"
    );
    assert!(
        client.contains(
            "golem.DefineFullAgentClient[CounterAgentID](\"CounterAgent\", golem.AgentClientSpec{})"
        ),
        "{client}"
    );
    // A method without parameters takes golem.Unit, as a hand-written one would.
    assert!(
        client.contains("Method[golem.Unit, float64](\"increment\")"),
        "{client}"
    );
    assert!(!client.contains("CounterAgentIncrementInput"), "{client}");
    // A method with no output returns only an error; one with an output
    // returns it and an error.
    assert!(
        client.contains(
            "func (c CounterAgentClient) Increment(ctx context.Context) (float64, error) {"
        ),
        "{client}"
    );
    assert!(
        client.contains("func (c CounterAgentClient) Add(ctx context.Context, by uint32) error {"),
        "{client}"
    );
    // Each method has the forms of a golem.MethodDef, each with a Must form,
    // and the constructors have Must forms too.
    for expected in [
        "func (c CounterAgentClient) MustIncrement(ctx context.Context) float64 {",
        "func (c CounterAgentClient) MustAdd(ctx context.Context, by uint32) {",
        "func (c CounterAgentClient) TriggerIncrement() (*golem.Invocation[float64], error) {",
        "func (c CounterAgentClient) TriggerAdd(by uint32) (*golem.Invocation[golem.Unit], error) {",
        "func (c CounterAgentClient) MustTriggerAdd(by uint32) *golem.Invocation[golem.Unit] {",
        "func (c CounterAgentClient) ScheduleAdd(at time.Time, by uint32) (*golem.Invocation[golem.Unit], error) {",
        "func (c CounterAgentClient) MustScheduleAdd(at time.Time, by uint32) *golem.Invocation[golem.Unit] {",
        "func (c CounterAgentClient) IncrementInvocation(id golem.InvocationID) *golem.Invocation[float64] {\n\treturn counterAgentIncrementMethod.Invocation(id)\n}",
        "func MustUpsertCounterAgent(id CounterAgentID) CounterAgentClient {",
        "func MustCreateCounterAgent(id CounterAgentID, opts ...golem.CreateOpt) CounterAgentClient {",
        "func MustGetCounterAgentByID(id golem.AgentID) CounterAgentClient {",
        "func (c CounterAgentClient) AgentID() (golem.AgentID, error) {",
        "func (c CounterAgentClient) MustAgentID() golem.AgentID {",
        "counterAgentIncrementMethod.Call(ctx, c.client,",
        "counterAgentIncrementMethod.MustCall(ctx, c.client,",
        // A scope card is lent to the awaited calls through a copy of the
        // client.
        "func (c CounterAgentClient) WithScopeCard(card golem.ScopeCard) CounterAgentClient {\n\treturn CounterAgentClient{client: c.client.WithScopeCard(card)}\n}",
        "// A scope card is valid only during the invocation that derived it.",
    ] {
        assert!(
            client.contains(expected),
            "missing {expected} in:\n{client}"
        );
    }
    // The handle replaces the future of an awaited call and the token of a
    // schedule.
    for removed in [
        "Async(",
        "golem.Future",
        "ScheduledInvocation",
        "InvocationMetadata",
    ] {
        assert!(
            !client.contains(removed),
            "unexpected {removed} in:\n{client}"
        );
    }
    let go_mod = generated.read("go.mod");
    assert!(
        go_mod.contains("module golem.local/bridge/counter-agent-guest-client"),
        "{go_mod}"
    );
}

#[test]
fn go_guest_kitchen_sink_is_gofmt_clean_and_vets(
    env: &GoEnv,
    #[tagged_as("go_guest_kitchen_sink")] generated: &GeneratedGo,
) {
    generated.assert_gofmt_clean(env);
    generated.assert_vets_for_wasip1(env);
}

/// The registrations are only checked at run time, so every generated type is
/// put through the SDK's codec: a malformed one fails here as a definition
/// error rather than on the first real call.
#[test]
fn go_guest_kitchen_sink_types_round_trip_through_the_sdk(
    env: &GoEnv,
    #[tagged_as("go_guest_kitchen_sink")] generated: &GeneratedGo,
) {
    let package = generated
        .read("types.go")
        .lines()
        .find_map(|l| l.strip_prefix("package ").map(str::to_string))
        .expect("a package clause");
    generated.run_native_test(
        env,
        &format!(
            r#"package {package}

import (
	"reflect"
	"testing"
	"time"

	"github.com/golemcloud/golem/sdks/go/core/values"
	"github.com/golemcloud/golem/sdks/go/golem"
)

func roundTrip[T any](t *testing.T, name string, in T) {{
	t.Helper()
	tv := golem.EncodeTypedValue(in)
	out, err := golem.DecodeTypedValue[T](tv)
	if err != nil {{
		t.Fatalf("%s: decode: %v", name, err)
	}}
	if !reflect.DeepEqual(in, out) {{
		t.Fatalf("%s: %#v round-tripped to %#v", name, in, out)
	}}
}}

func TestGeneratedTypesRoundTrip(t *testing.T) {{
	at := time.Date(2026, 9, 24, 12, 0, 0, 0, time.UTC)
	roundTrip(t, "record", ShopOrder{{
		OrderID: "o1", PlacedAt: at, Tags: map[string]uint32{{"a": 1}},
		Lines: []int64{{1, 2}}, Digest: [4]uint8{{1, 2, 3, 4}},
	}})
	roundTrip(t, "enum", ShopStatusInTransit)
	roundTrip(t, "flags", ShopPerms{{Read: true, WriteAll: true}})
	roundTrip(t, "variant, datetime", ShopEvent(ShopEventAt{{Value: at}}))
	roundTrip(t, "variant, text", ShopEvent(ShopEventNote{{Value: "hi"}}))
	roundTrip(t, "variant, option", ShopEvent(ShopEventMaybe{{Value: values.Some("x")}}))
	roundTrip(t, "variant, enum", ShopEvent(ShopEventStatus{{Value: ShopStatusPending}}))
	roundTrip(t, "variant, no payload", ShopEvent(ShopEventCleared{{}}))
	roundTrip(t, "union", ShopHandle(ShopHandleUser{{Value: "@ada"}}))
	roundTrip(t, "tuple", values.Tuple2[string, values.Char]{{A: "x", B: 'y'}})
	roundTrip(t, "result", values.Ok[uint64, string](7))
	if got := ShopStatusInTransit.String(); got != "in-transit" {{
		t.Fatalf("String() = %q", got)
	}}
}}
"#
        ),
    );
}

/// A named type that collides with a name the generator emits for the agent
/// itself is renamed away from it, since Go has one namespace per package, and
/// a method named like a client method is renamed away from that.
#[test]
fn go_guest_reserves_the_agent_level_names(env: &GoEnv) {
    let colliding = agent(
        "CounterAgent",
        "rust",
        vec![field("id", ref_to("CounterAgentID"))],
        vec![
            method("get", vec![], Some(ref_to("CounterAgentID"))),
            method("with-scope-card", vec![], None),
            method(
                "clear",
                vec![
                    field("ctx", SchemaType::string()),
                    field("context", SchemaType::string()),
                    field("ctx-2", SchemaType::string()),
                ],
                None,
            ),
        ],
        vec![def(
            "CounterAgentID",
            SchemaType::record(vec![named_field("value", SchemaType::string())]),
        )],
        AgentMode::Durable,
    );
    let generated = GeneratedGo::guest(env, colliding);
    generated.assert_vets_for_wasip1(env);
    let client = generated.read("client.go");
    assert!(
        client.contains("func (c CounterAgentClient) WithScopeCard2(ctx context.Context) error {"),
        "{client}"
    );
}

/// A card parameter or result is typed by its schema's polymorphic flag: a
/// concrete card is a golem.PermissionCard and a template card a
/// golem.PolymorphicPermissionCard, which the SDK does not convert into each
/// other.
#[test]
fn go_guest_client_types_permission_cards_by_kind(env: &GoEnv) {
    let card = |polymorphic| SchemaType::permission_card(PermissionCardSpec { polymorphic });
    let delegate = agent(
        "Delegate",
        "go",
        vec![field("name", SchemaType::string())],
        vec![method(
            "forward",
            vec![field("card", card(false)), field("template", card(true))],
            Some(card(true)),
        )],
        vec![],
        AgentMode::Durable,
    );
    let generated = GeneratedGo::guest(env, delegate);
    generated.assert_gofmt_clean(env);
    generated.assert_vets_for_wasip1(env);
    let client = generated.read("client.go");
    assert!(
        client.contains(
            "func (c DelegateClient) Forward(ctx context.Context, card golem.PermissionCard, template golem.PolymorphicPermissionCard) (golem.PolymorphicPermissionCard, error) {"
        ),
        "{client}"
    );
}

#[test_dep(tagged_as = "go_external_counter")]
fn go_external_counter(env: &GoEnv) -> GeneratedGo {
    GeneratedGo::external(env, counter_agent())
}

#[test_dep(tagged_as = "go_external_kitchen_sink")]
fn go_external_kitchen_sink(env: &GoEnv) -> GeneratedGo {
    GeneratedGo::external(env, kitchen_sink_agent())
}

#[test]
fn go_external_counter_is_gofmt_clean_and_vets(
    env: &GoEnv,
    #[tagged_as("go_external_counter")] generated: &GeneratedGo,
) {
    generated.assert_gofmt_clean(env);
    generated.assert_vets_natively(env);
}

/// An external client depends on the bridge runtime and core only: pulling in
/// the guest SDK would drag its WebAssembly bindings into an ordinary program.
#[test]
fn go_external_client_does_not_depend_on_the_guest_sdk(
    #[tagged_as("go_external_counter")] generated: &GeneratedGo,
) {
    let go_mod = generated.read("go.mod");
    assert!(
        go_mod.contains("module golem.local/bridge/counter-agent-client"),
        "{go_mod}"
    );
    assert!(
        go_mod.contains("github.com/golemcloud/golem/sdks/go/bridge"),
        "{go_mod}"
    );
    assert!(
        !go_mod.contains("github.com/golemcloud/golem/sdks/go/golem "),
        "{go_mod}"
    );
    for file in ["types.go", "codec.go", "client.go"] {
        let source = generated.read(file);
        assert!(!source.contains("sdks/go/golem\""), "{file}:\n{source}");
    }
}

#[test]
fn go_external_kitchen_sink_is_gofmt_clean_and_vets(
    env: &GoEnv,
    #[tagged_as("go_external_kitchen_sink")] generated: &GeneratedGo,
) {
    generated.assert_gofmt_clean(env);
    generated.assert_vets_natively(env);
}

/// Every generated conversion, checked against what actually travels: encode,
/// marshal to the REST wire form, unmarshal, decode.
#[test]
fn go_external_kitchen_sink_types_round_trip_through_the_wire(
    env: &GoEnv,
    #[tagged_as("go_external_kitchen_sink")] generated: &GeneratedGo,
) {
    let package = generated.package();
    generated.run_native_test(
        env,
        &format!(
            r##"package {package}

import (
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/golemcloud/golem/sdks/go/core/schema"
	"github.com/golemcloud/golem/sdks/go/core/values"
)

func roundTrip[T any](t *testing.T, name string, in T, enc func(T) schema.SchemaValue, dec func(schema.SchemaValue) (T, error)) {{
	t.Helper()
	data, err := schema.MarshalWireValue(enc(in))
	if err != nil {{
		t.Fatalf("%s: marshal: %v", name, err)
	}}
	sv, err := schema.UnmarshalWireValue(data)
	if err != nil {{
		t.Fatalf("%s: unmarshal: %v", name, err)
	}}
	out, err := dec(sv)
	if err != nil {{
		t.Fatalf("%s: decode: %v", name, err)
	}}
	if !reflect.DeepEqual(in, out) {{
		t.Fatalf("%s: %#v round-tripped to %#v", name, in, out)
	}}
}}

func TestGeneratedConversionsRoundTrip(t *testing.T) {{
	at := time.Date(2026, 9, 24, 12, 0, 0, 0, time.UTC)
	roundTrip(t, "record", ShopOrder{{
		OrderID: "o1", PlacedAt: at, Tags: map[string]uint32{{"a": 1, "b": 2}},
		Lines: []int64{{1, -2}}, Digest: [4]uint8{{1, 2, 3, 4}},
	}}, encodeShopOrder, decodeShopOrder)
	roundTrip(t, "enum", ShopStatusInTransit, encodeShopStatus, decodeShopStatus)
	roundTrip(t, "flags", ShopPerms{{WriteAll: true}}, encodeShopPerms, decodeShopPerms)
	for name, event := range map[string]ShopEvent{{
		"datetime":   ShopEventAt{{Value: at}},
		"text":       ShopEventNote{{Value: "hi"}},
		"option":     ShopEventMaybe{{Value: values.Some("x")}},
		"none":       ShopEventMaybe{{Value: values.None[string]()}},
		"enum":       ShopEventStatus{{Value: ShopStatusPending}},
		"no payload": ShopEventCleared{{}},
	}} {{
		roundTrip(t, "variant, "+name, event, encodeShopEvent, decodeShopEvent)
	}}
	roundTrip(t, "union", ShopHandle(ShopHandleTeam{{Value: "#core"}}), encodeShopHandle, decodeShopHandle)
}}

// A value of the wrong shape names the type it was decoded as.
func TestADecodingFailureNamesTheType(t *testing.T) {{
	_, err := decodeShopOrder(schema.RecordValue{{Fields: []schema.SchemaValue{{schema.StringValue{{Value: "o1"}}}}}})
	if err == nil || !strings.Contains(err.Error(), "ShopOrder") {{
		t.Fatalf("got %v", err)
	}}
	_, err = decodeShopEvent(schema.VariantValue{{Case: 9}})
	if err == nil || !strings.Contains(err.Error(), "ShopEvent has no case 9") {{
		t.Fatalf("got %v", err)
	}}
}}
"##
        ),
    );
}

/// The client itself, against a server that records what it is sent and
/// answers as the real one would.
#[test]
fn go_external_counter_client_speaks_the_rest_protocol(
    env: &GoEnv,
    #[tagged_as("go_external_counter")] generated: &GeneratedGo,
) {
    let package = generated.package();
    generated.run_native_test(
        env,
        &format!(
            r#"package {package}

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/golemcloud/golem/sdks/go/bridge"
)

func TestTheClientInvokesTriggersAndSchedules(t *testing.T) {{
	var bodies []map[string]any
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {{
		w.Header().Set("Content-Type", "application/json")
		switch r.URL.Path {{
		case "/v1/me/token":
			_, _ = io.WriteString(w, `{{"accountId":"account-id"}}`)
			return
		case "/v1/me/visible-environments":
			_, _ = io.WriteString(w, `{{"values":[{{"environment":{{"id":"env-id","name":"env"}},"application":{{"name":"app"}},"account":{{"id":"account-id"}}}}]}}`)
			return
		}}
		if r.URL.Path != "/v1/runtime/envs/env-id/agent-types/CounterAgent/invoke" {{
			t.Errorf("unexpected request %s %s", r.Method, r.URL.Path)
			w.WriteHeader(http.StatusNotFound)
			return
		}}
		raw, _ := io.ReadAll(r.Body)
		var body map[string]any
		_ = json.Unmarshal(raw, &body)
		bodies = append(bodies, body)
		result := ""
		if body["method"] == "increment" && body["mode"] == "await" {{
			result = `,"result":{{"graph":{{"root":{{"kind":"f64","value":{{}}}}}},"value":{{"kind":"f64","value":2.5}}}}`
		}}
		_, _ = io.WriteString(w, `{{"agentId":"00000000-0000-0000-0000-000000000001","idempotencyKey":"00000000-0000-0000-0000-000000000002"`+result+`}}`)
	}}))
	defer server.Close()

	client, err := UpsertCounterAgent(CounterAgentID{{Name: "c1"}}, bridge.WithConfiguration(bridge.Configuration{{
		Server: bridge.Custom(server.URL, "token"), AppName: "app", EnvName: "env",
	}}))
	if err != nil {{
		t.Fatal(err)
	}}
	ctx := context.Background()

	got, err := client.Increment(ctx)
	if err != nil || got != 2.5 {{
		t.Fatalf("Increment = %v, %v", got, err)
	}}
	if err := client.Add(ctx, 3); err != nil {{
		t.Fatal(err)
	}}
	if _, err := client.TriggerAdd(ctx, 4); err != nil {{
		t.Fatal(err)
	}}
	if _, err := client.ScheduleAdd(ctx, time.Date(2030, 1, 1, 0, 0, 0, 0, time.UTC), 5); err != nil {{
		t.Fatal(err)
	}}

	if len(bodies) != 4 {{
		t.Fatalf("%d requests", len(bodies))
	}}
	params := func(v any) string {{
		out, _ := json.Marshal(v)
		return string(out)
	}}
	if want := `{{"kind":"record","value":{{"fields":[{{"kind":"string","value":"c1"}}]}}}}`; params(bodies[0]["parameters"]) != want {{
		t.Fatalf("constructor arguments sent as %s", params(bodies[0]["parameters"]))
	}}
	if _, ok := bodies[0]["agentId"]; ok {{
		t.Fatalf("a client of upsert named its agent by ID: %v", bodies[0])
	}}
	if want := `{{"kind":"record","value":{{"fields":[{{"kind":"u32","value":3}}]}}}}`; params(bodies[1]["methodParameters"]) != want {{
		t.Fatalf("method arguments sent as %s", params(bodies[1]["methodParameters"]))
	}}
	for i, want := range []string{{"await", "await", "schedule", "schedule"}} {{
		if bodies[i]["mode"] != want {{
			t.Fatalf("request %d in mode %v, want %s", i, bodies[i]["mode"], want)
		}}
	}}
	if bodies[3]["scheduleAt"] != "2030-01-01T00:00:00Z" {{
		t.Fatalf("scheduled at %v", bodies[3]["scheduleAt"])
	}}
}}
"#
        ),
    );
}

/// An agent method whose name makes another's trigger name keeps its own, and
/// the trigger is renamed around it.
#[test]
fn go_external_method_names_do_not_collide(env: &GoEnv) {
    let colliding = agent(
        "Poller",
        "rust",
        vec![],
        vec![
            method("poll", vec![], None),
            method("trigger-poll", vec![], None),
            method("agent", vec![], None),
        ],
        vec![],
        AgentMode::Durable,
    );
    let generated = GeneratedGo::external(env, colliding);
    generated.assert_vets_natively(env);
    let client = generated.read("client.go");
    assert!(
        client.contains(") TriggerPoll(ctx context.Context) error {"),
        "{client}"
    );
    assert!(
        client.contains(") TriggerPoll2(ctx context.Context) (bridge.Receipt, error) {"),
        "{client}"
    );
    assert!(
        client.contains(") Agent2(ctx context.Context) error {"),
        "{client}"
    );
}

/// An agent whose methods partly take or return streams. The stream-bearing
/// ones are left out of Go clients — including a record type only they use —
/// and the client says so; the rest is generated and builds.
fn partly_streaming_agent() -> AgentTypeSchema {
    agent(
        "MediaAgent",
        "rust",
        vec![field("name", SchemaType::string())],
        vec![
            method("count", vec![], Some(SchemaType::u64())),
            method(
                "upload",
                vec![field(
                    "chunks",
                    SchemaType::stream(Some(SchemaType::list(SchemaType::u8()))),
                )],
                Some(SchemaType::u64()),
            ),
            method("feed", vec![], Some(ref_to("media.Feed"))),
        ],
        vec![def(
            "media.Feed",
            SchemaType::record(vec![named_field(
                "items",
                SchemaType::stream(Some(SchemaType::string())),
            )]),
        )],
        AgentMode::Durable,
    )
}

/// A guest client calls stream-bearing methods over RPC, so it keeps them,
/// spelling each stream as the SDK's `golem.AgentStream`.
#[test]
fn go_guest_client_generates_stream_bearing_methods(env: &GoEnv) {
    let generated = GeneratedGo::guest(env, partly_streaming_agent());
    let client = generated.read("client.go");
    assert!(client.contains(") Count("), "{client}");
    assert!(client.contains(") Upload("), "{client}");
    assert!(client.contains(") Feed("), "{client}");
    assert!(client.contains("golem.AgentStream[[]uint8]"), "{client}");
    // A trigger or a schedule cannot hand a stream back.
    assert!(client.contains(") MustUpload("), "{client}");
    assert!(client.contains(") TriggerCount("), "{client}");
    assert!(client.contains(") CountInvocation("), "{client}");
    assert!(!client.contains("TriggerUpload"), "{client}");
    assert!(!client.contains("ScheduleFeed"), "{client}");
    assert!(!client.contains("UploadInvocation"), "{client}");
    let types = generated.read("types.go");
    assert!(types.contains("golem.AgentStream[string]"), "{types}");
    generated.assert_gofmt_clean(env);
    generated.assert_vets_for_wasip1(env);
}

/// An external client calls stream-bearing methods over an invocation
/// session, spelling each stream as the bridge's `bridge.AgentStream`. They
/// only await: there is no trigger or schedule form.
#[test]
fn go_external_client_streams_over_a_session(env: &GoEnv) {
    let generated = GeneratedGo::external(env, partly_streaming_agent());
    let client = generated.read("client.go");
    for expected in [
        ") Count(ctx context.Context) (uint64, error)",
        ") Upload(ctx context.Context, chunks bridge.AgentStream[[]uint8]) (uint64, error)",
        "return bridge.CallStreaming(ctx, c.agent, \"upload\"",
        ") Feed(ctx context.Context) (MediaFeed, error)",
        ") TriggerCount(",
    ] {
        assert!(
            client.contains(expected),
            "missing {expected} in:\n{client}"
        );
    }
    assert!(!client.contains("TriggerUpload"), "{client}");
    assert!(!client.contains("ScheduleFeed"), "{client}");
    let types = generated.read("types.go");
    assert!(types.contains("bridge.AgentStream[string]"), "{types}");
    let codec = generated.read("codec.go");
    assert!(
        codec.contains("bridge.DecodeStream(bridge.DecodeString)"),
        "{codec}"
    );
    generated.assert_gofmt_clean(env);
    generated.assert_vets_natively(env);
}

fn quantity_agent() -> AgentTypeSchema {
    let kilograms = SchemaType::Quantity {
        spec: QuantitySpec {
            base_unit: "kg".into(),
            allowed_suffixes: vec![],
            min: None,
            max: None,
        },
        metadata: Default::default(),
    };
    let lengths = SchemaType::Quantity {
        spec: QuantitySpec {
            base_unit: "m".into(),
            allowed_suffixes: vec!["m".into(), "km".into()],
            min: None,
            max: None,
        },
        metadata: Default::default(),
    };
    agent(
        "ScaleAgent",
        "rust",
        vec![
            field("name", SchemaType::string()),
            field("limit", kilograms.clone()),
        ],
        vec![
            method(
                "weigh",
                vec![field("load", kilograms.clone())],
                Some(kilograms.clone()),
            ),
            method(
                "calibrate",
                vec![
                    field("readings", SchemaType::stream(Some(SchemaType::u32()))),
                    field("reference", kilograms),
                ],
                None,
            ),
            method("measure", vec![], Some(SchemaType::list(lengths.clone()))),
            method(
                "record",
                vec![field("legs", SchemaType::list(lengths))],
                None,
            ),
        ],
        vec![],
        AgentMode::Durable,
    )
}

/// A quantity is `values.Quantity[U]`, with one generated unit marker per
/// distinct unit.
#[test]
fn go_clients_spell_quantities_with_unit_markers(env: &GoEnv) {
    let guest = GeneratedGo::guest(env, quantity_agent());
    let types = guest.read("types.go");
    for expected in [
        "type UnitKg struct{}",
        "return \"kg\"",
        "type UnitM struct{}",
        "return []string{\"m\", \"km\"}",
    ] {
        assert!(types.contains(expected), "missing {expected} in:\n{types}");
    }
    let client = guest.read("client.go");
    assert!(client.contains("values.Quantity[UnitKg]"), "{client}");
    guest.assert_gofmt_clean(env);
    guest.assert_vets_for_wasip1(env);

    let external = GeneratedGo::external(env, quantity_agent());
    external.assert_gofmt_clean(env);
    external.assert_vets_natively(env);
    let package = external.package();
    external.run_native_test(
        env,
        &format!(
            r#"package {package}

import (
	"context"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/golemcloud/golem/sdks/go/bridge"
	"github.com/golemcloud/golem/sdks/go/core/schema"
	"github.com/golemcloud/golem/sdks/go/core/values"
)

func TestQuantitiesTravelInTheirUnit(t *testing.T) {{
	sv := bridge.EncodeQuantity(values.Quantity[UnitKg]{{Mantissa: 15, Scale: 1}})
	if sv.(schema.QuantityValueNode).Value.Unit != "kg" {{
		t.Fatalf("encoded as %#v", sv)
	}}
	back, err := bridge.DecodeQuantity[UnitM](schema.QuantityValueNode{{Value: schema.QuantityValue{{Mantissa: 2, Unit: "km"}}}})
	if err != nil || back.Unit != "km" {{
		t.Fatalf("decoded %#v, %v", back, err)
	}}
	if _, err := bridge.DecodeQuantity[UnitKg](schema.QuantityValueNode{{Value: schema.QuantityValue{{Unit: "lb"}}}}); err == nil {{
		t.Fatal("a quantity in a unit it does not accept was decoded")
	}}
}}

func TestAUnitTheCalleeDoesNotAcceptIsRefusedBeforeSending(t *testing.T) {{
	server := httptest.NewServer(http.HandlerFunc(func(http.ResponseWriter, *http.Request) {{
		t.Error("a value its schema refuses reached the server")
	}}))
	defer server.Close()
	configuration := bridge.WithConfiguration(bridge.Configuration{{
		Server: bridge.Custom(server.URL, "token"), AppName: "app", EnvName: "env",
	}})
	refused := func(what string, err error) {{
		t.Helper()
		var ee *bridge.EncodeError
		if !errors.As(err, &ee) || !strings.Contains(err.Error(), `unit "`) {{
			t.Fatalf("%s: got %v, want a *bridge.EncodeError", what, err)
		}}
	}}
	_, err := UpsertScaleAgent(ScaleAgentID{{Name: "s", Limit: values.Quantity[UnitKg]{{Mantissa: 1, Unit: "lb"}}}}, configuration)
	refused("id", err)
	client, err := UpsertScaleAgent(ScaleAgentID{{Name: "s", Limit: values.Quantity[UnitKg]{{Mantissa: 1}}}}, configuration)
	if err != nil {{
		t.Fatal(err)
	}}
	ctx := context.Background()
	pound := values.Quantity[UnitKg]{{Mantissa: 1, Unit: "lb"}}
	_, err = client.Weigh(ctx, pound)
	refused("call", err)
	_, err = client.TriggerWeigh(ctx, pound)
	refused("trigger", err)
	_, err = client.ScheduleWeigh(ctx, time.Now(), pound)
	refused("schedule", err)
	refused("nested", client.Record(ctx, []values.Quantity[UnitM]{{{{Mantissa: 1, Unit: "km"}}, {{Mantissa: 1, Unit: "mi"}}}}))
	// A stream before the refused argument stays with the caller.
	readings := bridge.StreamOf[uint32](1, 2)
	refused("streaming call", client.Calibrate(ctx, readings, pound))
	if got, err := readings.Collect(ctx); err != nil || len(got) != 2 {{
		t.Fatalf("the stream of a refused call read %v, %v", got, err)
	}}
}}
"#
        ),
    );
}

/// The host supplies the caller, so the generated clients have no caller, principal or context
/// parameter besides the Go context of the external client.
#[test]
fn go_clients_have_no_caller_field(env: &GoEnv) {
    let ledger = || {
        agent(
            "LedgerAgent",
            "go",
            vec![field("name", SchemaType::string())],
            vec![method(
                "charge",
                vec![field("amount", SchemaType::s64())],
                Some(SchemaType::string()),
            )],
            vec![],
            AgentMode::Durable,
        )
    };
    for generated in [
        GeneratedGo::guest(env, ledger()),
        GeneratedGo::external(env, ledger()),
    ] {
        let client = generated.read("client.go").to_lowercase();
        for identifier in client.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
            assert!(!matches!(identifier, "principal" | "caller"), "{client}");
        }
        // the guest client takes the arguments alone, the external one a ctx first
        assert!(
            client.contains("charge(amount int64)")
                || client.contains("charge(ctx context.context, amount int64)"),
            "{client}"
        );
        generated.assert_gofmt_clean(env);
    }
}

/// A constructor stream cannot be left out: without it there is no client.
#[test]
fn go_client_refuses_a_constructor_stream() {
    let streaming_id = agent(
        "Tail",
        "rust",
        vec![field(
            "source",
            SchemaType::stream(Some(SchemaType::string())),
        )],
        vec![method("count", vec![], Some(SchemaType::u64()))],
        vec![],
        AgentMode::Durable,
    );
    let dir = TempDir::new().unwrap();
    let err = GoBridgeGenerator::new_with_mode(
        streaming_id,
        Utf8Path::from_path(dir.path()).unwrap(),
        GoBridgeMode::ExternalRest,
    )
    .err()
    .expect("a constructor stream is refused");
    assert!(
        err.to_string().contains("its constructor takes a stream"),
        "{err}"
    );
}

/// The shared HTTP handler corpus decides which agents get clients: an ordinary
/// agent that exposes files keeps its client, and a router never gets one —
/// decided by the agent's kind, not its name.
#[test]
fn go_http_router_bridge_rejection_uses_kind_not_name() {
    let corpus: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../golem-service-base/tests/fixtures/http-handlers/corpus.json"
    ))
    .unwrap();
    let case = |id: &str| {
        corpus["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|case| case["id"] == id)
            .unwrap()
            .clone()
    };
    let regular_files = case("tooling-regular-files-still-callable");
    let router = case("tooling-router-clients");
    let dir = TempDir::new().unwrap();
    let path = Utf8Path::from_path(dir.path()).unwrap();
    for mode in [GoBridgeMode::ExternalRest, GoBridgeMode::GuestWasmRpc] {
        let mut metadata = agent(
            "HttpRouterLookingName",
            "go",
            vec![],
            vec![],
            vec![],
            AgentMode::Durable,
        );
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
                regular_files["input"]["filesystem_bindings"]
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
            GoBridgeGenerator::new_with_mode(metadata.clone(), path, mode).is_ok(),
            regular_files["expect"]["included"].as_bool().unwrap(),
            "tooling-regular-files-still-callable ({mode:?})"
        );

        metadata.type_name =
            golem_common::model::agent::AgentTypeName("OrdinaryLookingName".into());
        metadata.kind = golem_common::schema::agent::AgentTypeKind::HttpRouter;
        let result = GoBridgeGenerator::new_with_mode(metadata, path, mode);
        assert_eq!(
            result.is_ok(),
            router["expect"]["included"].as_bool().unwrap(),
            "tooling-router-clients ({mode:?})"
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

/// The grep tool extended with every surface a Go client spells differently:
/// an enum default, an optional stdin, a group with its own globals, a map
/// option, a defaulted positional, and one error name with two payloads.
fn go_grep_tool() -> Tool {
    let mut tool = grep_tool();
    let root = &mut tool.commands.nodes[0];
    root.globals.options[0].default = Some(SchemaValue::Enum { case: 2 });
    let body = root.body.as_mut().unwrap();
    body.stdin = Some(StreamSpec {
        doc: doc("haystack"),
        mime: vec![],
        required: false,
    });

    let replace = tool.commands.nodes[1].body.as_mut().unwrap();
    replace.stderr = Some(StreamSpec {
        doc: doc("diagnostics"),
        mime: vec![],
        required: false,
    });
    replace.errors = vec![ErrorCase {
        name: "bad-pattern".to_string(),
        doc: doc("bad pattern"),
        kind: ErrorKind::UsageError,
        exit_code: 2,
        payload: Some(SchemaType::u32()),
    }];

    let mut config = command_node("config");
    // A default that looks like the receiver placeholder stays as declared.
    config.globals.options = vec![OptionSpec {
        default: Some(SchemaValue::String("{}".to_string())),
        ..option("profile", OptionShape::Scalar(SchemaType::string()))
    }];
    config.subcommands = vec![CommandIndex(3)];
    let mut get = command_node("get");
    get.body = Some(CommandBody {
        positionals: Positionals {
            fixed: vec![Positional {
                default: Some(SchemaValue::String("all".to_string())),
                required: false,
                ..positional("key", SchemaType::string())
            }],
            tail: None,
        },
        options: vec![
            OptionSpec {
                default: Some(SchemaValue::Map {
                    entries: vec![(
                        SchemaValue::String("env".to_string()),
                        SchemaValue::String("dev".to_string()),
                    )],
                }),
                ..option(
                    "labels",
                    OptionShape::RepeatableMap(RepeatableMapShape {
                        repetition: Repetition::Repeated,
                        map_type: SchemaType::map(SchemaType::string(), SchemaType::string()),
                        duplicate_key_policy: DuplicateKeyPolicy::Reject,
                    }),
                )
            },
            OptionSpec {
                default: Some(SchemaValue::List { elements: vec![] }),
                ..option(
                    "tag",
                    OptionShape::RepeatableList(RepeatableListShape {
                        repetition: Repetition::Repeated,
                        item_type: SchemaType::string(),
                    }),
                )
            },
            OptionSpec {
                default: Some(SchemaValue::String("fast".to_string())),
                ..option("mode", OptionShape::OptionalScalar(SchemaType::string()))
            },
            OptionSpec {
                default: Some(SchemaValue::Path {
                    path: "out.json".to_string(),
                }),
                ..option(
                    "output",
                    OptionShape::Scalar(SchemaType::path(PathSpec {
                        direction: PathDirection::Output,
                        kind: PathKind::File,
                        allowed_mime_types: None,
                        allowed_extensions: None,
                    })),
                )
            },
        ],
        result: Some(ToolResultSpec {
            type_: SchemaType::option(SchemaType::string()),
            doc: doc("value"),
            formatters: vec![Formatter {
                name: "text".to_string(),
                doc: doc("text"),
            }],
            default_formatter: "text".to_string(),
        }),
        ..tool_body()
    });
    tool.commands.nodes[0].subcommands.push(CommandIndex(2));
    tool.commands.nodes.push(config);
    tool.commands.nodes.push(get);
    tool
}

/// A tool client declares the tool and its commands with the guest SDK's own
/// spec, so it must resolve without a definition error: the check runs a call,
/// which resolves the command before it finds there is no host to send to.
#[test]
fn go_guest_tool_client_is_gofmt_clean_vets_and_resolves(env: &GoEnv) {
    let generated = GeneratedGo::tool(env, go_grep_tool());
    let client = generated.read("client.go");
    for expected in [
        "type GrepTool struct{}",
        "var Tool = tool.DefineToolClient[GrepTool](\"grep\")",
        "var ErrIo = tool.DefineToolError[golem.Unit](Tool, \"io\"",
        "var ErrRootBadPattern = tool.DefineToolError[string](Tool, \"bad-pattern\"",
        "var ErrReplaceBadPattern = tool.DefineToolError[uint32](Tool, \"bad-pattern\"",
        "var _ = Tool.Globals[RootGlobals](",
        ".Default(ColorModeAuto)",
        "var configGroup = Tool.Group(\"config\")",
        "var _ = configGroup.Globals[ConfigGlobals](",
        "s.Option(&g.Profile).Default(\"{}\")",
        "var Root = Tool.Body[RootArgs, []string](",
        "var Replace = Tool.OutputCommand[ReplaceArgs, golem.Unit](\"replace\"",
        "s.Stdout().Required()",
        "s.Stderr()\n",
        "var ConfigGet = configGroup.Command[ConfigGetArgs, values.Option[string]](\"get\"",
        "s.Positional(&a.Key).Default(\"all\")",
        "s.Map(&a.Labels).Default(map[string]string{\"env\": \"dev\"})",
        "s.List(&a.Tag).Default(nil)",
        "s.Option(&a.Output).Default(\"out.json\")",
        "s.Option(&a.Mode).Default(\"fast\")",
        "s.Stdin(&a.Stdin).Optional()",
        "s.CountFlag(&a.Verbosity)",
    ] {
        assert!(
            client.contains(expected),
            "missing {expected} in:\n{client}"
        );
    }
    assert!(!client.contains("var ErrBadPattern"), "{client}");
    generated.assert_gofmt_clean(env);
    generated.assert_vets_for_wasip1(env);
    let package = generated.package();
    generated.run_native_test(
        env,
        &format!(
            r#"package {package}

import (
	"strings"
	"testing"

	"github.com/golemcloud/golem/sdks/go/golem"
)

func TestTheToolClientResolves(t *testing.T) {{
	if errs := golem.DefinitionErrors(); len(errs) > 0 {{
		t.Fatalf("definition errors: %v", errs)
	}}
	calls := []error{{}}
	_, err := Root.Call(func(a *RootArgs) {{ a.Pattern = "x"; a.Files = []string{{"a"}} }})
	calls = append(calls, err)
	_, err = Replace.Call(func(a *ReplaceArgs) {{ a.Pattern = "x" }})
	calls = append(calls, err)
	_, err = ConfigGet.Call(func(a *ConfigGetArgs) {{ a.Labels = map[string]string{{"k": "v"}} }})
	calls = append(calls, err)
	for _, err := range calls[1:] {{
		if err == nil || !strings.Contains(err.Error(), "only available inside a component") {{
			t.Errorf("a call did not reach the host: %v", err)
		}}
	}}
}}
"#
        ),
    );
}

/// An ephemeral agent has no durable identity, so its guest client offers
/// upsert only and declares the target's mode.
#[test]
fn go_guest_ephemeral_client_has_only_upsert(env: &GoEnv) {
    let request = agent(
        "RequestAgent",
        "rust",
        vec![field("route", SchemaType::string())],
        vec![method("run", vec![], Some(SchemaType::string()))],
        vec![],
        AgentMode::Ephemeral,
    );
    let generated = GeneratedGo::guest(env, request);
    let client = generated.read("client.go");
    assert!(
        client.contains("golem.AgentClientSpec{Mode: golem.Ephemeral}"),
        "{client}"
    );
    assert!(
        client.contains("func UpsertRequestAgent(id RequestAgentID) (RequestAgentClient, error) {"),
        "{client}"
    );
    assert!(client.contains("func MustUpsertRequestAgent("), "{client}");
    for absent in [
        "func CreateRequestAgent(",
        "func GetRequestAgentByID(",
        "AgentID()",
    ] {
        assert!(
            !client.contains(absent),
            "unexpected {absent} in:\n{client}"
        );
    }
    generated.assert_gofmt_clean(env);
    generated.assert_vets_for_wasip1(env);
}

/// An ephemeral agent's external client offers upsert only, and reports the
/// one-shot instance that ran with each awaited result.
#[test]
fn go_external_ephemeral_client_reports_the_instance(env: &GoEnv) {
    let request = agent(
        "RequestAgent",
        "rust",
        vec![field("route", SchemaType::string())],
        vec![
            method("run", vec![], Some(SchemaType::string())),
            method("touch", vec![], None),
        ],
        vec![],
        AgentMode::Ephemeral,
    );
    let generated = GeneratedGo::external(env, request);
    let client = generated.read("client.go");
    for expected in [
        "func UpsertRequestAgent(id RequestAgentID, opts ...bridge.AgentOption) (RequestAgentClient, error) {",
        "Run(ctx context.Context) (bridge.InvocationResult[string], error)",
        "return bridge.CallWithID(ctx, c.agent, \"run\"",
        "Touch(ctx context.Context) (bridge.Receipt, error)",
    ] {
        assert!(
            client.contains(expected),
            "missing {expected} in:\n{client}"
        );
    }
    for absent in [
        "func CreateRequestAgent(",
        "func GetRequestAgentByID(",
        "AgentID(ctx",
    ] {
        assert!(
            !client.contains(absent),
            "unexpected {absent} in:\n{client}"
        );
    }
    generated.assert_gofmt_clean(env);
    generated.assert_vets_natively(env);
}

fn configured_counter_agent() -> AgentTypeSchema {
    let mut configured = counter_agent();
    configured.schema.defs.push(def(
        "cfg.Db",
        SchemaType::record(vec![
            named_field("host", SchemaType::string()),
            named_field("mode", ref_to("cfg.Mode")),
        ]),
    ));
    configured.schema.defs.push(def(
        "cfg.Mode",
        SchemaType::r#enum(vec!["read-only".into(), "read-write".into()]),
    ));
    configured.config = vec![
        local_config(vec!["greeting"], SchemaType::string()),
        local_config(vec!["limits", "max-items"], SchemaType::u16()),
        local_config(vec!["db"], ref_to("cfg.Db")),
        AgentConfigDeclarationSchema {
            source: AgentConfigSource::Secret,
            default_value: None,
            path: vec!["token".into()],
            value_type: SchemaType::string(),
        },
    ];
    configured
}

/// A guest client of an agent with local configuration gets the same typed
/// configuration struct, applied as per-path entries.
#[test]
fn go_guest_client_overrides_typed_configuration(env: &GoEnv) {
    let generated = GeneratedGo::guest(env, configured_counter_agent());
    let client = generated.read("client.go");
    for expected in [
        "type CounterAgentConfig struct",
        "LimitsMaxItems values.Option[uint16]",
        "func WithCounterAgentConfig(cfg CounterAgentConfig) golem.CreateOpt {",
        "golem.ConfigEntryOf([]string{\"limits\", \"max-items\"}, v)",
        "func CreateCounterAgent(id CounterAgentID, opts ...golem.CreateOpt) (CounterAgentClient, error) {",
        "func UpsertCounterAgent(id CounterAgentID) (CounterAgentClient, error) {",
    ] {
        assert!(
            client.contains(expected),
            "missing {expected} in:\n{client}"
        );
    }
    assert!(!client.contains("Token"), "{client}");
    generated.assert_gofmt_clean(env);
    generated.assert_vets_for_wasip1(env);
}

/// An agent with local configuration gets a typed configuration struct whose
/// set fields travel as canonical JSON; secret configuration is left out.
#[test]
fn go_external_client_overrides_typed_configuration(env: &GoEnv) {
    let generated = GeneratedGo::external(env, configured_counter_agent());
    let client = generated.read("client.go");
    assert!(
        client.contains("type CounterAgentConfig struct"),
        "{client}"
    );
    assert!(!client.contains("Token"), "{client}");
    generated.assert_gofmt_clean(env);
    generated.assert_vets_natively(env);

    let package = generated.package();
    generated.run_native_test(
        env,
        &format!(
            r#"package {package}

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"testing"

	"github.com/golemcloud/golem/sdks/go/bridge"
	"github.com/golemcloud/golem/sdks/go/core/values"
)

func TestSetConfigurationFieldsTravelAsCanonicalJSON(t *testing.T) {{
	const agentID = "00000000-0000-0000-0000-000000000001"
	var created, invoked map[string]json.RawMessage
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {{
		w.Header().Set("Content-Type", "application/json")
		switch r.URL.Path {{
		case "/v1/me/token":
			_, _ = io.WriteString(w, `{{"accountId":"account-id"}}`)
			return
		case "/v1/me/visible-environments":
			_, _ = io.WriteString(w, `{{"values":[{{"environment":{{"id":"env-id","name":"env"}},"application":{{"name":"app"}},"account":{{"id":"account-id"}}}}]}}`)
			return
		}}
		raw, _ := io.ReadAll(r.Body)
		var body map[string]json.RawMessage
		_ = json.Unmarshal(raw, &body)
		switch r.URL.Path {{
		case "/v1/runtime/envs/env-id/agent-types/CounterAgent/agents":
			created = body
			w.WriteHeader(http.StatusCreated)
			_, _ = io.WriteString(w, `{{"agentId":"`+agentID+`","agentFingerprint":"00000000-0000-0000-0000-00000000000f"}}`)
		case "/v1/runtime/envs/env-id/agent-types/CounterAgent/invoke":
			invoked = body
			_, _ = io.WriteString(w, `{{"agentId":"`+agentID+`","idempotencyKey":"00000000-0000-0000-0000-000000000002"}}`)
		default:
			t.Errorf("unexpected request %s %s", r.Method, r.URL.Path)
			w.WriteHeader(http.StatusNotFound)
		}}
	}}))
	defer server.Close()

	ctx := context.Background()
	client, err := CreateCounterAgent(ctx, CounterAgentID{{Name: "c1"}},
		bridge.WithConfiguration(bridge.Configuration{{
			Server: bridge.Custom(server.URL, "token"), AppName: "app", EnvName: "env",
		}}),
		bridge.Keyed(),
		bridge.WithEnv("MODE", "test"),
		WithCounterAgentConfig(CounterAgentConfig{{
			LimitsMaxItems: values.Some[uint16](7),
			Db:             values.Some(CfgDb{{Host: "h", Mode: CfgModeReadWrite}}),
		}}),
	)
	if err != nil {{
		t.Fatal(err)
	}}
	want := `[{{"path":["limits","max-items"],"value":7}},{{"path":["db"],"value":{{"host":"h","mode":"read-write"}}}}]`
	if config := string(created["config"]); config != want {{
		t.Fatalf("config sent as %s, want %s", config, want)
	}}
	if keyed := string(created["keyed"]); keyed != "true" {{
		t.Fatalf("keyed sent as %s", keyed)
	}}
	if env := string(created["env"]); env != `{{"MODE":"test"}}` {{
		t.Fatalf("env sent as %s", env)
	}}
	id, err := client.AgentID(ctx)
	if err != nil || id.String() != agentID {{
		t.Fatalf("AgentID = %v, %v", id, err)
	}}
	if err := client.Add(ctx, 1); err != nil {{
		t.Fatal(err)
	}}
	if got := string(invoked["agentId"]); got != `"`+agentID+`"` {{
		t.Fatalf("invocation named its agent as %s", got)
	}}
	if _, ok := invoked["parameters"]; ok {{
		t.Fatalf("invocation of a created agent sent its parameters: %v", invoked)
	}}
}}
"#
        ),
    );
}

fn restricted_agent() -> AgentTypeSchema {
    let bounded = SchemaType::U32 {
        restrictions: Some(NumericRestrictions {
            min: Some(NumericBound::Unsigned(1)),
            max: Some(NumericBound::Unsigned(10)),
            unit: Some("px".into()),
        }),
        metadata: Default::default(),
    };
    let label = SchemaType::text(TextRestrictions {
        languages: Some(vec!["en".into(), "de".into()]),
        min_length: None,
        max_length: Some(40),
        regex: Some("^[a-z]+,[0-9]$".into()),
    });
    let output = SchemaType::path(PathSpec {
        direction: PathDirection::Output,
        kind: PathKind::File,
        allowed_mime_types: None,
        allowed_extensions: Some(vec!["png".into()]),
    });
    agent(
        "ShapeAgent",
        "rust",
        vec![field("name", SchemaType::string())],
        vec![method(
            "draw",
            vec![
                field("box", ref_to("shape.Box")),
                field("count", SchemaType::option(bounded.clone())),
                field("out", output),
            ],
            None,
        )],
        vec![def(
            "shape.Box",
            SchemaType::record(vec![
                named_field("width", bounded),
                named_field("name", SchemaType::string()),
                named_field("label", label.clone()),
                named_field("tags", SchemaType::list(label)),
            ]),
        )],
        AgentMode::Durable,
    )
}

/// A restricted field carries a `golem` tag, so the schema the SDK derives
/// from the generated type matches the one it came from; the tags line up as
/// gofmt writes them.
#[test]
fn go_clients_tag_restricted_fields(env: &GoEnv) {
    for generated in [
        GeneratedGo::guest(env, restricted_agent()),
        GeneratedGo::external(env, restricted_agent()),
    ] {
        let types = generated.read("types.go");
        for expected in [
            r#"`golem:"min=1,max=10,unit=px"`"#,
            r#"`golem:"languages=en|de,maxLength=40,regex=^[a-z]+,[0-9]$"`"#,
        ] {
            assert!(types.contains(expected), "missing {expected} in:\n{types}");
        }
        generated.assert_gofmt_clean(env);
    }
    let guest = GeneratedGo::guest(env, restricted_agent());
    let client = guest.read("client.go");
    for expected in [
        r#"`golem:"min=1,max=10,unit=px"`"#,
        r#"`golem:"direction=output,kind=file,extensions=png"`"#,
    ] {
        assert!(
            client.contains(expected),
            "missing {expected} in:\n{client}"
        );
    }
    guest.assert_vets_for_wasip1(env);
}

fn unstructured(role: Role, inline: SchemaType) -> SchemaType {
    let mut typ = SchemaType::variant(vec![
        variant_case("inline", Some(inline)),
        variant_case("url", Some(SchemaType::url(Default::default()))),
    ]);
    typ.metadata_mut().role = Some(role);
    typ
}

fn content_agent() -> AgentTypeSchema {
    let any_text = || unstructured(Role::UnstructuredText, SchemaType::text(Default::default()));
    let any_binary = || {
        unstructured(
            Role::UnstructuredBinary,
            SchemaType::binary(Default::default()),
        )
    };
    let doc = unstructured(
        Role::UnstructuredText,
        SchemaType::text(TextRestrictions {
            languages: Some(vec!["en".into(), "de".into()]),
            min_length: None,
            max_length: None,
            regex: None,
        }),
    );
    let basic = multimodal(vec![
        variant_case("Text", Some(any_text())),
        variant_case("Binary", Some(any_binary())),
    ]);
    let figures = multimodal(vec![
        variant_case("Caption", Some(any_text())),
        variant_case("Chart", Some(SchemaType::list(SchemaType::s32()))),
    ]);
    agent(
        "ContentAgent",
        "rust",
        vec![field("name", SchemaType::string())],
        vec![
            method(
                "summarize",
                vec![field("doc", doc), field("photo", any_binary())],
                Some(basic),
            ),
            method("figures", vec![], Some(figures)),
        ],
        vec![],
        AgentMode::Durable,
    )
}

/// Role-marked content is spelled with the SDK's shared content types, not
/// declared as variants, with a generated marker for a language list.
#[test]
fn go_clients_spell_unstructured_and_multimodal_content(env: &GoEnv) {
    for generated in [
        GeneratedGo::guest(env, content_agent()),
        GeneratedGo::external(env, content_agent()),
    ] {
        let client = generated.read("client.go");
        for expected in [
            "values.UnstructuredText[LanguagesEnDe]",
            "values.UnstructuredBinary[values.AnyMimeType]",
            "values.MultimodalOf[values.Modality]",
        ] {
            assert!(
                client.contains(expected),
                "missing {expected} in:\n{client}"
            );
        }
        assert!(
            client
                .match_indices("values.MultimodalOf[")
                .any(|(at, _)| !client[at..].starts_with("values.MultimodalOf[values.Modality]")),
            "missing the custom multimodal in:\n{client}"
        );
        let types = generated.read("types.go");
        assert!(types.contains("type LanguagesEnDe struct{}"), "{types}");
        assert!(types.contains("Caption"), "{types}");
        assert!(
            !types.contains("Inline"),
            "an unstructured variant was declared:\n{types}"
        );
        generated.assert_gofmt_clean(env);
    }
    let guest = GeneratedGo::guest(env, content_agent());
    guest.assert_vets_for_wasip1(env);
    let external = GeneratedGo::external(env, content_agent());
    external.assert_vets_natively(env);
    let code = external.read("client.go") + &external.read("codec.go");
    for expected in [
        "bridge.EncodeUnstructuredText[LanguagesEnDe]",
        "bridge.DecodeMultimodal(sv, bridge.DecodeModality)",
    ] {
        assert!(code.contains(expected), "missing {expected} in:\n{code}");
    }
}

/// A parameter named like a local or a codec function the generated method
/// body uses keeps the method compiling.
#[test]
fn go_external_parameters_avoid_the_generated_locals(env: &GoEnv) {
    let agent_type = agent(
        "Cleaner",
        "rust",
        vec![],
        vec![
            method("clear", vec![field("err", SchemaType::string())], None),
            method(
                "send",
                vec![
                    field("encode-node", SchemaType::string()),
                    field("decode-node", SchemaType::string()),
                    field("node", ref_to("Node")),
                ],
                Some(ref_to("Node")),
            ),
        ],
        vec![def(
            "Node",
            SchemaType::record(vec![named_field("value", SchemaType::string())]),
        )],
        AgentMode::Durable,
    );
    let generated = GeneratedGo::external(env, agent_type);
    generated.assert_vets_natively(env);
}

/// A variant case type and a record share Go's package namespace: the case
/// named `EventCreated` steps aside for the record of that name, and the
/// declarations, codecs and registration all use the name it gets.
#[test]
fn go_case_types_avoid_other_package_names(env: &GoEnv) {
    let colliding = agent(
        "Journal",
        "rust",
        vec![],
        vec![method(
            "record",
            vec![
                field("event", ref_to("Event")),
                field("created", ref_to("EventCreated")),
            ],
            Some(ref_to("Event")),
        )],
        vec![
            def(
                "Event",
                SchemaType::variant(vec![variant_case("created", None)]),
            ),
            def(
                "EventCreated",
                SchemaType::record(vec![named_field("at", SchemaType::string())]),
            ),
        ],
        AgentMode::Durable,
    );
    let guest = GeneratedGo::guest(env, colliding.clone());
    guest.assert_vets_for_wasip1(env);
    let external = GeneratedGo::external(env, colliding);
    external.assert_vets_natively(env);
    let types = external.read("types.go");
    assert!(types.contains("type EventCreated struct {"), "{types}");
    assert!(types.contains("type EventCreated2 struct{}"), "{types}");
}

/// Two groups whose paths join to the same name (`repo foo-bar` and
/// `repo foo bar`) get distinct variables.
#[test]
fn go_tool_group_names_do_not_collide(env: &GoEnv) {
    let mut tool = go_grep_tool();
    let first = tool.commands.nodes.len() as i32;
    let mut repo = command_node("repo");
    repo.subcommands = vec![CommandIndex(first + 1), CommandIndex(first + 3)];
    let mut joined = command_node("foo-bar");
    joined.subcommands = vec![CommandIndex(first + 2)];
    let mut show = command_node("show");
    show.body = Some(tool_body());
    let mut first_part = command_node("foo");
    first_part.subcommands = vec![CommandIndex(first + 4)];
    let mut bar = command_node("bar");
    bar.subcommands = vec![CommandIndex(first + 5)];
    tool.commands.nodes[0].subcommands.push(CommandIndex(first));
    tool.commands
        .nodes
        .extend([repo, joined, show.clone(), first_part, bar, show]);
    let generated = GeneratedGo::tool(env, tool);
    generated.assert_vets_for_wasip1(env);
}

/// An optional text default with a language has no Go spelling that keeps the
/// language, so generating the tool client fails rather than sending plain
/// text or no default at all; so does any default of an optional field, which
/// the Go SDK does not accept.
#[test]
fn go_tool_client_refuses_a_default_it_cannot_carry_whole() {
    let mut tool = go_grep_tool();
    let get = tool.commands.nodes[3].body.as_mut().unwrap();
    get.options.push(OptionSpec {
        default: Some(SchemaValue::Option {
            inner: Some(Box::new(SchemaValue::Text(
                golem_common::schema::schema_value::TextValuePayload {
                    text: "bonjour".to_string(),
                    language: Some("fr".to_string()),
                },
            ))),
        }),
        ..option(
            "greeting",
            OptionShape::Scalar(SchemaType::option(SchemaType::text(
                golem_common::schema::schema_type::TextRestrictions::default(),
            ))),
        )
    });
    let dir = TempDir::new().unwrap();
    let target = Utf8Path::from_path(dir.path()).unwrap();
    let err = GoToolBridgeGenerator::new(tool, target, true)
        .expect("a generator")
        .generate()
        .expect_err("the default cannot be represented");
    assert!(
        format!("{err:#}").contains("greeting"),
        "unexpected error: {err:#}"
    );
}

/// Shapes that Go agents do not produce but agents in other languages do: a
/// one-element tuple, named definitions that are not records or sum types, and
/// a record that holds an option of itself. `Holder` gathers them so the
/// external conversions can be reached through one named codec.
fn edge_shapes_agent() -> AgentTypeSchema {
    let node = SchemaType::record(vec![
        named_field("value", SchemaType::u32()),
        named_field("next", SchemaType::option(ref_to("shapes.Node"))),
    ]);
    let holder = SchemaType::record(vec![
        named_field("single", SchemaType::tuple(vec![SchemaType::bool()])),
        named_field("pair", ref_to("shapes.Pair")),
        named_field("ids", ref_to("shapes.Ids")),
        named_field("chain", ref_to("shapes.Node")),
    ]);
    agent(
        "EdgeShapes",
        "rust",
        vec![field("name", SchemaType::string())],
        vec![
            method(
                "single",
                vec![field("flag", SchemaType::tuple(vec![SchemaType::string()]))],
                Some(SchemaType::tuple(vec![SchemaType::bool()])),
            ),
            method(
                "pair",
                vec![field("ids", ref_to("shapes.Ids"))],
                Some(ref_to("shapes.Pair")),
            ),
            method(
                "chain",
                vec![field("node", ref_to("shapes.Node"))],
                Some(ref_to("shapes.Node")),
            ),
            method("hold", vec![field("holder", ref_to("shapes.Holder"))], None),
        ],
        vec![
            def(
                "shapes.Pair",
                SchemaType::tuple(vec![SchemaType::string(), SchemaType::bool()]),
            ),
            def("shapes.Ids", SchemaType::list(SchemaType::string())),
            def("shapes.Node", node),
            def("shapes.Holder", holder),
        ],
        AgentMode::Durable,
    )
}

#[test]
fn go_guest_client_spells_the_edge_shapes(env: &GoEnv) {
    let generated = GeneratedGo::guest(env, edge_shapes_agent());
    let types = generated.read("types.go");
    for expected in [
        "type ShapesPair = values.Tuple2[string, bool]",
        "type ShapesIds = []string",
        "Next  *ShapesNode",
        "Single values.Tuple1[bool]",
    ] {
        assert!(types.contains(expected), "missing {expected} in:\n{types}");
    }
    generated.assert_gofmt_clean(env);
    generated.assert_vets_for_wasip1(env);
    let package = generated.package();
    generated.run_native_test(
        env,
        &format!(
            r#"package {package}

import (
	"reflect"
	"testing"

	"github.com/golemcloud/golem/sdks/go/core/values"
	"github.com/golemcloud/golem/sdks/go/golem"
)

func roundTrip[T any](t *testing.T, name string, in T) {{
	t.Helper()
	tv := golem.EncodeTypedValue(in)
	out, err := golem.DecodeTypedValue[T](tv)
	if err != nil {{
		t.Fatalf("%s: decode: %v", name, err)
	}}
	if !reflect.DeepEqual(in, out) {{
		t.Fatalf("%s: %#v round-tripped to %#v", name, in, out)
	}}
}}

func TestEdgeShapesRoundTrip(t *testing.T) {{
	if errs := golem.DefinitionErrors(); len(errs) > 0 {{
		t.Fatalf("definition errors: %v", errs)
	}}
	roundTrip(t, "1-tuple", values.Tuple1[bool]{{A: true}})
	roundTrip(t, "named tuple", ShapesPair{{A: "x", B: true}})
	roundTrip(t, "named list", ShapesIds{{"a", "b"}})
	roundTrip(t, "recursive option", ShapesNode{{Value: 1, Next: &ShapesNode{{Value: 2}}}})
	roundTrip(t, "holder", ShapesHolder{{
		Single: values.Tuple1[bool]{{A: true}},
		Pair:   ShapesPair{{A: "p", B: false}},
		Ids:    ShapesIds{{"i"}},
		Chain:  ShapesNode{{Value: 3, Next: &ShapesNode{{Value: 4}}}},
	}})
}}
"#
        ),
    );
}

#[test]
fn go_external_client_converts_the_edge_shapes(env: &GoEnv) {
    let generated = GeneratedGo::external(env, edge_shapes_agent());
    generated.assert_gofmt_clean(env);
    generated.assert_vets_natively(env);
    let package = generated.package();
    generated.run_native_test(
        env,
        &format!(
            r##"package {package}

import (
	"reflect"
	"testing"

	"github.com/golemcloud/golem/sdks/go/core/schema"
	"github.com/golemcloud/golem/sdks/go/core/values"
)

func TestEdgeShapesConvertThroughTheWire(t *testing.T) {{
	in := ShapesHolder{{
		Single: values.Tuple1[bool]{{A: true}},
		Pair:   ShapesPair{{A: "p", B: true}},
		Ids:    ShapesIds{{"a", "b"}},
		Chain:  ShapesNode{{Value: 1, Next: &ShapesNode{{Value: 2}}}},
	}}
	sv := encodeShapesHolder(in)
	fields := sv.(schema.RecordValue).Fields
	// The host keeps a 1-tuple a tuple, and the recursive option an option.
	if single, ok := fields[0].(schema.TupleValue); !ok || len(single.Elements) != 1 {{
		t.Fatalf("the 1-tuple travelled as %#v", fields[0])
	}}
	next := fields[3].(schema.RecordValue).Fields[1]
	if option, ok := next.(schema.OptionValue); !ok || option.Value == nil {{
		t.Fatalf("the next node travelled as %#v", next)
	}}
	data, err := schema.MarshalWireValue(sv)
	if err != nil {{
		t.Fatalf("marshal: %v", err)
	}}
	back, err := schema.UnmarshalWireValue(data)
	if err != nil {{
		t.Fatalf("unmarshal: %v", err)
	}}
	out, err := decodeShapesHolder(back)
	if err != nil {{
		t.Fatalf("decode: %v", err)
	}}
	if !reflect.DeepEqual(in, out) {{
		t.Fatalf("%#v round-tripped to %#v", in, out)
	}}
}}
"##
        ),
    );
}

/// A definition that holds itself only through tuples, lists and options has
/// no Go spelling, since a Go alias cannot refer to itself; generation says so.
#[test]
fn go_client_refuses_a_named_definition_that_holds_itself_without_a_record() {
    let direct = vec![def(
        "shapes.Tree",
        SchemaType::tuple(vec![SchemaType::list(ref_to("shapes.Tree"))]),
    )];
    let through_another = vec![
        def("shapes.Tree", SchemaType::list(ref_to("shapes.Forest"))),
        def("shapes.Forest", SchemaType::list(ref_to("shapes.Tree"))),
    ];
    for defs in [direct, through_another] {
        for mode in [GoBridgeMode::GuestWasmRpc, GoBridgeMode::ExternalRest] {
            let looping = agent(
                "Looping",
                "rust",
                vec![field("name", SchemaType::string())],
                vec![method("tree", vec![], Some(ref_to("shapes.Tree")))],
                defs.clone(),
                AgentMode::Durable,
            );
            let dir = TempDir::new().unwrap();
            let target = Utf8Path::from_path(dir.path()).unwrap();
            let mut generator =
                GoBridgeGenerator::new_with_mode(looping, target, mode).expect("a generator");
            let err = generator
                .generate()
                .expect_err("a self-referring alias has no Go spelling");
            assert!(
                format!("{err:#}").contains("ShapesTree")
                    || format!("{err:#}").contains("ShapesForest"),
                "unexpected error: {err:#}"
            );
        }
    }
}

/// A quantity default is spelled as a quantity literal with the option's unit
/// marker.
#[test]
fn go_tool_client_spells_a_quantity_default(env: &GoEnv) {
    let mut tool = go_grep_tool();
    let get = tool.commands.nodes[3].body.as_mut().unwrap();
    get.options.push(OptionSpec {
        default: Some(SchemaValue::Quantity(
            golem_common::schema::schema_type::QuantityValue {
                mantissa: 15,
                scale: 1,
                unit: "kg".to_string(),
            },
        )),
        ..option(
            "limit",
            OptionShape::Scalar(SchemaType::Quantity {
                spec: QuantitySpec {
                    base_unit: "kg".into(),
                    allowed_suffixes: vec![],
                    min: None,
                    max: None,
                },
                metadata: Default::default(),
            }),
        )
    });
    let generated = GeneratedGo::tool(env, tool);
    let client = generated.read("client.go");
    assert!(
        client.contains("s.Option(&a.Limit).Default(values.Quantity[")
            && client.contains("]{Mantissa: 15, Scale: 1, Unit: \"kg\"})"),
        "{client}"
    );
    generated.assert_gofmt_clean(env);
    generated.assert_vets_for_wasip1(env);
    let package = generated.package();
    generated.run_native_test(
        env,
        &format!(
            r#"package {package}

import (
	"testing"

	"github.com/golemcloud/golem/sdks/go/golem"
)

func TestTheQuantityDefaultResolves(t *testing.T) {{
	if errs := golem.DefinitionErrors(); len(errs) > 0 {{
		t.Fatalf("definition errors: %v", errs)
	}}
}}
"#
        ),
    );
}

/// Result arms without a value and the empty tuple, as a Rust callee publishes
/// `Result<(), E>` and `()`.
fn unit_shapes() -> SchemaType {
    let unit_ok = SchemaType::result(ResultSpec {
        ok: None,
        err: Some(Box::new(SchemaType::string())),
    });
    let unit_err = SchemaType::result(ResultSpec {
        ok: Some(Box::new(SchemaType::string())),
        err: None,
    });
    let unit_both = SchemaType::result(ResultSpec {
        ok: None,
        err: None,
    });
    SchemaType::record(vec![
        named_field("done", unit_ok),
        named_field("failed", unit_err),
        named_field("either", unit_both),
        named_field("nothing", SchemaType::tuple(vec![])),
    ])
}

fn unit_shapes_agent() -> AgentTypeSchema {
    agent(
        "UnitShapes",
        "rust",
        vec![field("name", SchemaType::string())],
        vec![
            method(
                "finish",
                vec![field("holder", ref_to("units.Holder"))],
                Some(SchemaType::result(ResultSpec {
                    ok: None,
                    err: Some(Box::new(SchemaType::string())),
                })),
            ),
            method(
                "nothing",
                vec![field("unit", SchemaType::tuple(vec![]))],
                None,
            ),
        ],
        vec![def("units.Holder", unit_shapes())],
        AgentMode::Durable,
    )
}

/// The callee's own schema for `units.Holder`, in the wire form a Go test reads.
fn unit_shapes_graph() -> String {
    let graph = golem_common::schema::graph::SchemaGraph {
        defs: vec![],
        root: unit_shapes(),
    };
    serde_json::to_string(&serde_json::to_string(&graph).unwrap()).unwrap()
}

/// A guest client sends a unit arm without a payload and the empty tuple as
/// one, which is what the callee's schema says: the SDK publishes the callee's
/// schema for the generated type, and its values pack against the callee's.
#[test]
fn go_guest_client_sends_unit_arms_without_a_payload(env: &GoEnv) {
    let generated = GeneratedGo::guest(env, unit_shapes_agent());
    let types = generated.read("types.go");
    for expected in [
        "Done    values.Result[values.Unit, string]",
        "Failed  values.Result[string, values.Unit]",
        "Either  values.Result[values.Unit, values.Unit]",
        "Nothing values.Unit",
    ] {
        assert!(types.contains(expected), "missing {expected} in:\n{types}");
    }
    generated.assert_gofmt_clean(env);
    generated.assert_vets_for_wasip1(env);
    let package = generated.package();
    let graph = unit_shapes_graph();
    generated.run_native_test(
        env,
        &format!(
            r#"package {package}

import (
	"encoding/json"
	"reflect"
	"testing"

	"github.com/golemcloud/golem/sdks/go/core/schema"
	"github.com/golemcloud/golem/sdks/go/core/values"
	"github.com/golemcloud/golem/sdks/go/golem"
)

func TestUnitShapesFollowTheCalleeSchema(t *testing.T) {{
	if errs := golem.DefinitionErrors(); len(errs) > 0 {{
		t.Fatalf("definition errors: %v", errs)
	}}
	graph, err := schema.UnmarshalWireGraph([]byte({graph}))
	if err != nil {{
		t.Fatal(err)
	}}
	callee := schema.NewRef(graph)
	for _, in := range []UnitsHolder{{
		{{Done: values.Ok[values.Unit, string](values.Unit{{}}), Failed: values.Err[string](values.Unit{{}}), Either: values.Ok[values.Unit, values.Unit](values.Unit{{}})}},
		{{Done: values.Err[values.Unit]("boom"), Failed: values.Ok[string, values.Unit]("fine"), Either: values.Err[values.Unit](values.Unit{{}})}},
	}} {{
		tv := golem.EncodeTypedValue(in)
		canonical, err := tv.JSON()
		if err != nil {{
			t.Fatal(err)
		}}
		// The callee's schema accepts what the SDK sends.
		if _, err := callee.PackJSON(canonical); err != nil {{
			data, _ := json.Marshal(canonical)
			t.Fatalf("the callee refuses %s: %v", data, err)
		}}
		// And what the callee sends decodes.
		back, err := tv.WithJSON(canonical)
		if err != nil {{
			t.Fatal(err)
		}}
		out, err := golem.DecodeTypedValue[UnitsHolder](back)
		if err != nil {{
			t.Fatal(err)
		}}
		if !reflect.DeepEqual(in, out) {{
			t.Fatalf("%#v round-tripped to %#v", in, out)
		}}
	}}
}}
"#
        ),
    );
}

/// An external client converts unit arms and the empty tuple to values the
/// callee's schema accepts, and back.
#[test]
fn go_external_client_converts_unit_arms_and_the_empty_tuple(env: &GoEnv) {
    let generated = GeneratedGo::external(env, unit_shapes_agent());
    generated.assert_gofmt_clean(env);
    generated.assert_vets_natively(env);
    let package = generated.package();
    let graph = unit_shapes_graph();
    generated.run_native_test(
        env,
        &format!(
            r#"package {package}

import (
	"reflect"
	"testing"

	"github.com/golemcloud/golem/sdks/go/core/schema"
	"github.com/golemcloud/golem/sdks/go/core/values"
)

func TestUnitShapesConvertThroughTheWire(t *testing.T) {{
	graph, err := schema.UnmarshalWireGraph([]byte({graph}))
	if err != nil {{
		t.Fatal(err)
	}}
	callee := schema.NewRef(graph)
	for _, in := range []UnitsHolder{{
		{{Done: values.Ok[values.Unit, string](values.Unit{{}}), Failed: values.Err[string](values.Unit{{}}), Either: values.Ok[values.Unit, values.Unit](values.Unit{{}})}},
		{{Done: values.Err[values.Unit]("boom"), Failed: values.Ok[string, values.Unit]("fine"), Either: values.Err[values.Unit](values.Unit{{}})}},
	}} {{
		data, err := schema.MarshalWireValue(encodeUnitsHolder(in))
		if err != nil {{
			t.Fatal(err)
		}}
		sv, err := schema.UnmarshalWireValue(data)
		if err != nil {{
			t.Fatal(err)
		}}
		if err := callee.Validate(sv); err != nil {{
			t.Fatalf("the callee refuses %s: %v", data, err)
		}}
		out, err := decodeUnitsHolder(sv)
		if err != nil {{
			t.Fatal(err)
		}}
		if !reflect.DeepEqual(in, out) {{
			t.Fatalf("%#v round-tripped to %#v", in, out)
		}}
	}}
}}
"#
        ),
    );
}

/// Every kind a value can take at the agent boundary that the other shape
/// agents leave out: bare rich scalars, nested and composed containers, maps
/// over each kind of key, the widest tuple, and a union told apart by fields.
fn kinds_holder() -> SchemaType {
    let wide = SchemaType::tuple(vec![
        SchemaType::bool(),
        SchemaType::s8(),
        SchemaType::s16(),
        SchemaType::u16(),
        SchemaType::f32(),
        SchemaType::char(),
        SchemaType::string(),
        SchemaType::uuid(),
    ]);
    SchemaType::record(vec![
        named_field("bin", SchemaType::binary(Default::default())),
        named_field("text", SchemaType::text(Default::default())),
        named_field(
            "file",
            SchemaType::path(PathSpec {
                direction: PathDirection::Input,
                kind: PathKind::File,
                allowed_mime_types: None,
                allowed_extensions: None,
            }),
        ),
        named_field("link", SchemaType::url(Default::default())),
        named_field("id", SchemaType::uuid()),
        named_field(
            "maybe-maybe",
            SchemaType::option(SchemaType::option(SchemaType::string())),
        ),
        named_field(
            "maybe-list",
            SchemaType::option(SchemaType::list(SchemaType::u8())),
        ),
        named_field(
            "list-maybe",
            SchemaType::list(SchemaType::option(SchemaType::s32())),
        ),
        named_field(
            "maybe-result",
            SchemaType::option(SchemaType::result(ResultSpec {
                ok: Some(Box::new(SchemaType::u8())),
                err: Some(Box::new(SchemaType::string())),
            })),
        ),
        named_field(
            "grid",
            SchemaType::fixed_list(SchemaType::fixed_list(SchemaType::u8(), 2), 2),
        ),
        named_field(
            "slots",
            SchemaType::fixed_list(SchemaType::option(ref_to("kinds.Shape")), 2),
        ),
        named_field(
            "by-flag",
            SchemaType::map(SchemaType::bool(), SchemaType::string()),
        ),
        named_field(
            "by-char",
            SchemaType::map(SchemaType::char(), SchemaType::u8()),
        ),
        named_field(
            "by-float",
            SchemaType::map(SchemaType::f64(), SchemaType::string()),
        ),
        named_field(
            "by-signed",
            SchemaType::map(SchemaType::s64(), SchemaType::list(SchemaType::string())),
        ),
        named_field("wide", wide),
        named_field("shapes", SchemaType::list(ref_to("kinds.Shape"))),
    ])
}

fn kinds_shape() -> SchemaType {
    use golem_common::schema::schema_type::FieldDiscriminator;
    SchemaType::union(UnionSpec {
        branches: vec![
            UnionBranch {
                tag: "square".into(),
                body: ref_to("kinds.Square"),
                discriminator: DiscriminatorRule::FieldEquals(FieldDiscriminator {
                    field_name: "kind".into(),
                    literal: Some("square".into()),
                }),
                metadata: Default::default(),
            },
            UnionBranch {
                tag: "circle".into(),
                body: ref_to("kinds.Circle"),
                discriminator: DiscriminatorRule::FieldAbsent {
                    field_name: "kind".into(),
                },
                metadata: Default::default(),
            },
        ],
    })
}

fn kinds_defs() -> Vec<golem_common::schema::SchemaTypeDef> {
    vec![
        def("kinds.Holder", kinds_holder()),
        def("kinds.Shape", kinds_shape()),
        def(
            "kinds.Square",
            SchemaType::record(vec![
                named_field("kind", SchemaType::string()),
                named_field("side", SchemaType::u32()),
            ]),
        ),
        def(
            "kinds.Circle",
            SchemaType::record(vec![named_field("radius", SchemaType::f64())]),
        ),
    ]
}

fn kinds_agent() -> AgentTypeSchema {
    agent(
        "Kinds",
        "rust",
        vec![field("name", SchemaType::string())],
        vec![
            method(
                "echo",
                vec![field("holder", ref_to("kinds.Holder"))],
                Some(ref_to("kinds.Holder")),
            ),
            method(
                "leaves",
                vec![
                    field("bin", SchemaType::binary(Default::default())),
                    field("text", SchemaType::text(Default::default())),
                ],
                Some(SchemaType::fixed_list(SchemaType::string(), 3)),
            ),
        ],
        kinds_defs(),
        AgentMode::Durable,
    )
}

/// The callee's own schema for `kinds.Holder`, in the wire form a Go test reads.
fn kinds_graph() -> String {
    let graph = golem_common::schema::graph::SchemaGraph {
        defs: kinds_defs(),
        root: ref_to("kinds.Holder"),
    };
    serde_json::to_string(&serde_json::to_string(&graph).unwrap()).unwrap()
}

/// Go values for `kinds.Holder`, shared by the guest and the external check.
const KINDS_VALUES: &str = r#"func kindsValues() []KindsHolder {
	id := values.UUID{1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16}
	square := KindsShape(KindsShapeSquare{Value: KindsSquare{Kind: "square", Side: 3}})
	circle := KindsShape(KindsShapeCircle{Value: KindsCircle{Radius: 1.5}})
	return []KindsHolder{
		{
			Bin: values.Binary{0, 255}, Text: "hi", File: "/in/a.txt", Link: "https://golem.cloud", ID: id,
			MaybeMaybe:  values.Some(values.Some("x")),
			MaybeList:   values.Some([]uint8{1, 2}),
			ListMaybe:   []values.Option[int32]{values.Some[int32](-1), values.None[int32]()},
			MaybeResult: values.Some(values.Err[uint8]("bad")),
			Grid:        [2][2]uint8{{1, 2}, {3, 4}},
			Slots:       [2]values.Option[KindsShape]{values.Some(square), values.None[KindsShape]()},
			ByFlag:      map[bool]string{true: "yes", false: "no"},
			ByChar:      map[values.Char]uint8{'a': 1, 'é': 2},
			ByFloat:     map[float64]string{-0.5: "neg", 2.25: "pos"},
			BySigned:    map[int64][]string{-7: {"a"}, 7: {}},
			Wide:        values.Tuple8[bool, int8, int16, uint16, float32, values.Char, string, values.UUID]{A: true, B: -8, C: -16, D: 16, E: 0.25, F: 'z', G: "g", H: id},
			Shapes:      []KindsShape{square, circle},
		},
		{
			Bin: values.Binary{}, File: "out", Link: "urn:x", MaybeMaybe: values.Some(values.None[string]()),
			MaybeList: values.None[[]uint8](), ListMaybe: []values.Option[int32]{},
			MaybeResult: values.None[values.Result[uint8, string]](),
			ByFlag: map[bool]string{}, ByChar: map[values.Char]uint8{}, ByFloat: map[float64]string{},
			BySigned: map[int64][]string{}, Shapes: []KindsShape{},
		},
	}
}
"#;

/// A guest client's values for every remaining kind have the shape the
/// callee's schema states, and decode back unchanged.
#[test]
fn go_guest_client_carries_every_boundary_kind(env: &GoEnv) {
    let generated = GeneratedGo::guest(env, kinds_agent());
    generated.assert_gofmt_clean(env);
    generated.assert_vets_for_wasip1(env);
    let client = generated.read("client.go");
    assert!(
        client.contains(
            "func (c KindsClient) Leaves(ctx context.Context, bin values.Binary, text values.Text) ([3]string, error) {"
        ),
        "{client}"
    );
    let package = generated.package();
    let graph = kinds_graph();
    generated.run_native_test(
        env,
        &format!(
            r#"package {package}

import (
	"encoding/json"
	"reflect"
	"testing"

	"github.com/golemcloud/golem/sdks/go/core/schema"
	"github.com/golemcloud/golem/sdks/go/core/values"
	"github.com/golemcloud/golem/sdks/go/golem"
)

{KINDS_VALUES}
func TestEveryKindFollowsTheCalleeSchema(t *testing.T) {{
	if errs := golem.DefinitionErrors(); len(errs) > 0 {{
		t.Fatalf("definition errors: %v", errs)
	}}
	graph, err := schema.UnmarshalWireGraph([]byte({graph}))
	if err != nil {{
		t.Fatal(err)
	}}
	callee := schema.NewRef(graph)
	for _, in := range kindsValues() {{
		// An RPC argument travels as a positional value tree, so the callee
		// checks the shape the SDK encodes, not the caller's field names.
		tv := golem.EncodeTypedValue(in)
		canonical, err := tv.JSON()
		if err != nil {{
			t.Fatal(err)
		}}
		sv, err := tv.Schema().PackJSON(canonical)
		if err != nil {{
			t.Fatal(err)
		}}
		if err := callee.Validate(sv); err != nil {{
			data, _ := json.Marshal(canonical)
			t.Fatalf("the callee refuses %s: %v", data, err)
		}}
		out, err := golem.DecodeTypedValue[KindsHolder](tv)
		if err != nil {{
			t.Fatal(err)
		}}
		if !reflect.DeepEqual(in, out) {{
			t.Fatalf("%#v round-tripped to %#v", in, out)
		}}
	}}
}}
"#
        ),
    );
}

/// An external client converts every remaining kind to values the callee's
/// schema accepts, through the REST wire form, and back.
#[test]
fn go_external_client_converts_every_boundary_kind(env: &GoEnv) {
    let generated = GeneratedGo::external(env, kinds_agent());
    generated.assert_gofmt_clean(env);
    generated.assert_vets_natively(env);
    let package = generated.package();
    let graph = kinds_graph();
    generated.run_native_test(
        env,
        &format!(
            r#"package {package}

import (
	"reflect"
	"testing"

	"github.com/golemcloud/golem/sdks/go/core/schema"
	"github.com/golemcloud/golem/sdks/go/core/values"
)

{KINDS_VALUES}
func TestEveryKindConvertsThroughTheWire(t *testing.T) {{
	graph, err := schema.UnmarshalWireGraph([]byte({graph}))
	if err != nil {{
		t.Fatal(err)
	}}
	callee := schema.NewRef(graph)
	for _, in := range kindsValues() {{
		data, err := schema.MarshalWireValue(encodeKindsHolder(in))
		if err != nil {{
			t.Fatal(err)
		}}
		sv, err := schema.UnmarshalWireValue(data)
		if err != nil {{
			t.Fatal(err)
		}}
		if err := callee.Validate(sv); err != nil {{
			t.Fatalf("the callee refuses %s: %v", data, err)
		}}
		out, err := decodeKindsHolder(sv)
		if err != nil {{
			t.Fatal(err)
		}}
		if !reflect.DeepEqual(in, out) {{
			t.Fatalf("%#v round-tripped to %#v", in, out)
		}}
	}}
}}
"#
        ),
    );
}
