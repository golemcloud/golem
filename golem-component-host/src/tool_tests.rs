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

use golem_common::schema::proptest_strategies::{
    schema_graph_strategy, transportable_schema_value_strategy,
};
use golem_common::schema::tool::test_support::{
    empty_body, kitchen_sink_tool, root, tool_with_root,
};
use golem_schema::schema::graph::SchemaGraph;
use golem_schema::schema::schema_type::{NamedFieldType, SchemaType};
use golem_schema::schema::tool::wit::wire;
use golem_schema::schema::tool::*;
use proptest::prelude::*;
use test_r::test;

fn wit_interface<'a>(source: &'a str, name: &str) -> &'a str {
    let marker = format!("interface {name} {{");
    let start = source
        .find(&marker)
        .unwrap_or_else(|| panic!("missing WIT interface `{name}`"));
    let body_start = start + marker.len();
    let mut depth = 1_u32;

    for (offset, character) in source[body_start..].char_indices() {
        match character {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return &source[body_start..body_start + offset];
                }
            }
            _ => {}
        }
    }

    panic!("unterminated WIT interface `{name}`")
}

fn wit_functions(interface: &str) -> std::collections::BTreeSet<&str> {
    interface
        .lines()
        .filter_map(|line| {
            let (name, declaration) = line.trim().split_once(':')?;
            declaration.contains("func(").then_some(name.trim())
        })
        .collect()
}

#[test]
fn middleware_bypass_wit_exposes_only_definition_discovery_and_runtime_owned_underlying_calls() {
    let host = include_str!("../wit/deps/golem-tool/host.wit");
    let middleware = include_str!("../wit/deps/golem-tool/middleware.wit");

    assert_eq!(
        wit_functions(wit_interface(host, "host")),
        [
            "create",
            "create-output",
            "create-stdin",
            "create-stdin-from-stream",
            "fail",
            "finish",
            "get-all-tools",
            "get-tool",
            "invoke-and-await",
            "schedule",
            "trigger",
            "wait",
            "write",
        ]
        .into_iter()
        .collect()
    );
    assert_eq!(
        wit_functions(wit_interface(middleware, "tool-middleware-guest")),
        [
            "discover-tool-middlewares",
            "get-tool-middleware",
            "invoke-tool-middleware",
        ]
        .into_iter()
        .collect(),
        "middleware discovery describes component exports; it must not be treated as installed-chain enumeration"
    );

    let underlying = wit_interface(middleware, "underlying");
    assert_eq!(
        wit_functions(underlying),
        ["cancel", "get", "invoke"].into_iter().collect()
    );
    assert!(!underlying.contains("constructor("));
    assert!(!underlying.contains("static func"));
}

#[test]
fn native_wire_round_trip_is_lossless() {
    let tool = kitchen_sink_tool();
    let wire = wire::Tool::try_from(&tool).expect("native -> wire should succeed");
    let back = Tool::try_from(&wire).expect("wire -> native should succeed");
    assert_eq!(tool, back);
}

// ============================================================
// property-based round-trip strategies
// ============================================================

fn arb_ident() -> impl Strategy<Value = String> {
    "[a-z][a-z0-9_-]{0,7}".prop_map(|s| s)
}

fn arb_text() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9 _.-]{0,12}".prop_map(|s| s)
}

fn arb_char() -> impl Strategy<Value = char> {
    prop::char::range('!', '~')
}

/// Self-contained `SchemaType`s (primitives plus a few composites, no `Ref`s),
/// so the embedding `Tool` needs no shared `defs`. The `defs`/`Ref` path is
/// covered separately by [`tool_with_defs_round_trip`].
fn arb_schema_type() -> impl Strategy<Value = SchemaType> {
    let leaf = prop_oneof![
        Just(SchemaType::string()),
        Just(SchemaType::bool()),
        Just(SchemaType::s32()),
        Just(SchemaType::s64()),
        Just(SchemaType::u32()),
        Just(SchemaType::f64()),
        prop::collection::vec(arb_ident(), 1..4).prop_map(SchemaType::r#enum),
    ];
    leaf.prop_recursive(3, 24, 3, |inner| {
        prop_oneof![
            inner.clone().prop_map(SchemaType::list),
            inner.clone().prop_map(SchemaType::option),
            prop::collection::vec((arb_ident(), inner.clone()), 0..3).prop_map(|fields| {
                SchemaType::record(
                    fields
                        .into_iter()
                        .map(|(name, body)| NamedFieldType {
                            name,
                            body,
                            metadata: Default::default(),
                        })
                        .collect(),
                )
            }),
        ]
    })
}

fn arb_example() -> impl Strategy<Value = Example> {
    (arb_text(), arb_text()).prop_map(|(title, body)| Example { title, body })
}

fn arb_doc() -> impl Strategy<Value = Doc> {
    (
        arb_text(),
        arb_text(),
        prop::collection::vec(arb_example(), 0..3),
    )
        .prop_map(|(summary, description, examples)| Doc {
            summary,
            description,
            examples,
        })
}

fn arb_bool_flag_shape() -> impl Strategy<Value = BoolFlagShape> {
    (any::<bool>(), any::<bool>())
        .prop_map(|(default, negatable)| BoolFlagShape { default, negatable })
}

fn arb_flag_shape() -> impl Strategy<Value = FlagShape> {
    prop_oneof![
        arb_bool_flag_shape().prop_map(FlagShape::BoolFlag),
        prop::option::of(any::<u32>()).prop_map(FlagShape::CountFlag),
    ]
}

fn arb_flag_spec() -> impl Strategy<Value = FlagSpec> {
    (
        arb_ident(),
        prop::option::of(arb_char()),
        prop::collection::vec(arb_ident(), 0..3),
        arb_doc(),
        arb_flag_shape(),
        prop::option::of(arb_ident()),
    )
        .prop_map(|(long, short, aliases, doc, shape, env_var)| FlagSpec {
            long,
            short,
            aliases,
            doc,
            shape,
            env_var,
        })
}

fn arb_repetition() -> impl Strategy<Value = Repetition> {
    prop_oneof![
        Just(Repetition::Repeated),
        arb_char().prop_map(Repetition::Delimited),
        arb_char().prop_map(Repetition::Either),
    ]
}

fn arb_quantifier() -> impl Strategy<Value = Quantifier> {
    prop_oneof![Just(Quantifier::All), Just(Quantifier::Any)]
}

fn arb_stream_spec() -> impl Strategy<Value = StreamSpec> {
    (
        arb_doc(),
        prop::collection::vec(arb_ident(), 0..3),
        any::<bool>(),
    )
        .prop_map(|(doc, mime, required)| StreamSpec {
            doc,
            mime,
            required,
        })
}

fn arb_formatter() -> impl Strategy<Value = Formatter> {
    (arb_ident(), arb_doc()).prop_map(|(name, doc)| Formatter { name, doc })
}

fn arb_error_kind() -> impl Strategy<Value = ErrorKind> {
    prop_oneof![Just(ErrorKind::UsageError), Just(ErrorKind::RuntimeError)]
}

fn arb_command_annotations() -> impl Strategy<Value = CommandAnnotations> {
    (
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        proptest::option::of(any::<u64>()),
    )
        .prop_map(
            |(read_only, destructive, idempotent, open_world, cache_ttl_nanos)| {
                CommandAnnotations {
                    read_only,
                    destructive,
                    idempotent,
                    open_world,
                    cache_ttl_nanos,
                }
            },
        )
}

fn arb_duplicate_key_policy() -> impl Strategy<Value = DuplicateKeyPolicy> {
    prop_oneof![
        Just(DuplicateKeyPolicy::Reject),
        Just(DuplicateKeyPolicy::LastWins)
    ]
}

fn arb_option_shape() -> impl Strategy<Value = OptionShape> {
    prop_oneof![
        arb_schema_type().prop_map(OptionShape::Scalar),
        arb_schema_type().prop_map(OptionShape::OptionalScalar),
        (arb_repetition(), arb_schema_type()).prop_map(|(repetition, item_type)| {
            OptionShape::RepeatableList(RepeatableListShape {
                repetition,
                item_type,
            })
        }),
        (
            arb_repetition(),
            arb_schema_type(),
            arb_schema_type(),
            arb_duplicate_key_policy()
        )
            .prop_map(|(repetition, key, value, duplicate_key_policy)| {
                OptionShape::RepeatableMap(RepeatableMapShape {
                    repetition,
                    map_type: SchemaType::map(key, value),
                    duplicate_key_policy,
                })
            }),
    ]
}

fn arb_option_spec() -> impl Strategy<Value = OptionSpec> {
    (
        arb_ident(),
        prop::option::of(arb_char()),
        prop::collection::vec(arb_ident(), 0..3),
        arb_doc(),
        prop::option::of(arb_ident()),
        arb_option_shape(),
        prop::option::of(transportable_schema_value_strategy()),
        any::<bool>(),
        prop::option::of(arb_ident()),
    )
        .prop_map(
            |(long, short, aliases, doc, value_name, shape, default, required, env_var)| {
                OptionSpec {
                    long,
                    short,
                    aliases,
                    doc,
                    value_name,
                    shape,
                    default,
                    required,
                    env_var,
                }
            },
        )
}

fn arb_positional() -> impl Strategy<Value = Positional> {
    (
        arb_ident(),
        arb_doc(),
        prop::option::of(arb_ident()),
        arb_schema_type(),
        prop::option::of(transportable_schema_value_strategy()),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(name, doc, value_name, type_, default, required, accepts_stdio)| Positional {
                name,
                doc,
                value_name,
                type_,
                default,
                required,
                accepts_stdio,
            },
        )
}

fn arb_tail_positional() -> impl Strategy<Value = TailPositional> {
    (
        arb_ident(),
        arb_doc(),
        prop::option::of(arb_ident()),
        arb_schema_type(),
        any::<u32>(),
        prop::option::of(any::<u32>()),
        prop::option::of(arb_ident()),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(name, doc, value_name, item_type, min, max, separator, verbatim, accepts_stdio)| {
                TailPositional {
                    name,
                    doc,
                    value_name,
                    item_type,
                    min,
                    max,
                    separator,
                    verbatim,
                    accepts_stdio,
                }
            },
        )
}

fn arb_positionals() -> impl Strategy<Value = Positionals> {
    (
        prop::collection::vec(arb_positional(), 0..3),
        prop::option::of(arb_tail_positional()),
    )
        .prop_map(|(fixed, tail)| Positionals { fixed, tail })
}

fn arb_value_is_ref() -> impl Strategy<Value = ValueIsRef> {
    (arb_ident(), transportable_schema_value_strategy())
        .prop_map(|(name, value)| ValueIsRef { name, value })
}

fn arb_ref() -> impl Strategy<Value = Ref> {
    prop_oneof![
        arb_ident().prop_map(Ref::Present),
        arb_value_is_ref().prop_map(Ref::ValueIs),
    ]
}

fn arb_refs() -> impl Strategy<Value = Vec<Ref>> {
    prop::collection::vec(arb_ref(), 0..3)
}

fn arb_ref_group() -> impl Strategy<Value = RefGroup> {
    arb_refs().prop_map(|refs| RefGroup { refs })
}

fn arb_constraint() -> impl Strategy<Value = Constraint> {
    prop_oneof![
        arb_refs().prop_map(Constraint::RequiresAll),
        arb_refs().prop_map(Constraint::AllOrNone),
        arb_refs().prop_map(Constraint::RequiresAny),
        prop::collection::vec(arb_ref_group(), 0..3).prop_map(Constraint::MutexGroups),
        (arb_quantifier(), arb_refs(), arb_quantifier(), arb_refs()).prop_map(
            |(lhs_quant, lhs, rhs_quant, rhs)| Constraint::Implies(ImpliesC {
                lhs_quant,
                lhs,
                rhs_quant,
                rhs,
            })
        ),
        (arb_quantifier(), arb_refs(), arb_refs()).prop_map(|(lhs_quant, lhs, rhs)| {
            Constraint::Forbids(ForbidsC {
                lhs_quant,
                lhs,
                rhs,
            })
        }),
    ]
}

fn arb_result_spec() -> impl Strategy<Value = ResultSpec> {
    (
        arb_schema_type(),
        arb_doc(),
        prop::collection::vec(arb_formatter(), 0..3),
        arb_ident(),
    )
        .prop_map(|(type_, doc, formatters, default_formatter)| ResultSpec {
            type_,
            doc,
            formatters,
            default_formatter,
        })
}

fn arb_error_case() -> impl Strategy<Value = ErrorCase> {
    (
        arb_ident(),
        arb_doc(),
        arb_error_kind(),
        any::<u8>(),
        prop::option::of(arb_schema_type()),
    )
        .prop_map(|(name, doc, kind, exit_code, payload)| ErrorCase {
            name,
            doc,
            kind,
            exit_code,
            payload,
        })
}

fn arb_globals() -> impl Strategy<Value = Globals> {
    (
        prop::collection::vec(arb_option_spec(), 0..3),
        prop::collection::vec(arb_flag_spec(), 0..3),
    )
        .prop_map(|(options, flags)| Globals { options, flags })
}

fn arb_command_body() -> impl Strategy<Value = CommandBody> {
    (
        arb_positionals(),
        prop::collection::vec(arb_option_spec(), 0..2),
        prop::collection::vec(arb_flag_spec(), 0..2),
        prop::collection::vec(arb_constraint(), 0..2),
        prop::option::of(arb_stream_spec()),
        prop::option::of(arb_stream_spec()),
        prop::option::of(arb_stream_spec()),
        prop::option::of(arb_result_spec()),
        prop::collection::vec(arb_error_case(), 0..2),
        prop::option::of(arb_command_annotations()),
        prop::option::of(arb_text()),
    )
        .prop_map(
            |(
                positionals,
                options,
                flags,
                constraints,
                stdin,
                stdout,
                stderr,
                result,
                errors,
                annotations,
                prompt_hint,
            )| {
                CommandBody {
                    prompt_hint,
                    resource_read: None,
                    positionals,
                    options,
                    flags,
                    constraints,
                    stdin,
                    stdout,
                    stderr,
                    result,
                    errors,
                    annotations,
                }
            },
        )
}

fn arb_command_node() -> impl Strategy<Value = CommandNode> {
    (
        arb_ident(),
        prop::collection::vec(arb_ident(), 0..3),
        arb_doc(),
        arb_globals(),
        prop::collection::vec(any::<i32>().prop_map(CommandIndex), 0..3),
        prop::option::of(arb_command_body()),
    )
        .prop_map(
            |(name, aliases, doc, globals, subcommands, body)| CommandNode {
                name,
                aliases,
                doc,
                http: None,
                globals,
                subcommands,
                body,
            },
        )
}

fn arb_command_tree() -> impl Strategy<Value = CommandTree> {
    prop::collection::vec(arb_command_node(), 1..4).prop_map(|nodes| CommandTree { nodes })
}

fn arb_tool() -> impl Strategy<Value = Tool> {
    (arb_text(), arb_command_tree()).prop_map(|(version, commands)| Tool {
        version,
        requires_filesystem: false,
        http_mount: None,
        commands,
        schema: SchemaGraph::empty(),
    })
}

// ============================================================
// property-based round-trip tests
// ============================================================
//
// The `From`-based, context-free conversions round-trip directly. The
// graph-folding / value-bearing conversions are exercised by embedding an
// arbitrary value in a minimal `Tool` and round-tripping through the public
// `TryFrom` boundary.

/// Round-trip a tool through the wire form.
fn rt(tool: &Tool) -> Tool {
    let wire = wire::Tool::try_from(tool).expect("native -> wire");
    Tool::try_from(&wire).expect("wire -> native")
}

#[test]
fn native_wire_round_trip_preserves_filesystem_requirement() {
    for requires_filesystem in [false, true] {
        let mut tool = tool_with_root(root("tool"));
        tool.requires_filesystem = requires_filesystem;
        assert_eq!(rt(&tool), tool);
    }
}

/// A single-root tool whose body is produced by `f`.
fn body_with(f: impl FnOnce(&mut CommandBody)) -> Tool {
    let mut body = empty_body();
    f(&mut body);
    let mut node = root("root");
    node.body = Some(body);
    tool_with_root(node)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn doc_round_trip(d in arb_doc()) {
        prop_assert_eq!(Doc::from(&wire::Doc::from(&d)), d);
    }

    #[test]
    fn example_round_trip(e in arb_example()) {
        prop_assert_eq!(Example::from(&wire::Example::from(&e)), e);
    }

    #[test]
    fn flag_spec_round_trip(f in arb_flag_spec()) {
        prop_assert_eq!(FlagSpec::from(&wire::FlagSpec::from(&f)), f);
    }

    #[test]
    fn flag_shape_round_trip(s in arb_flag_shape()) {
        prop_assert_eq!(FlagShape::from(&wire::FlagShape::from(&s)), s);
    }

    #[test]
    fn bool_flag_shape_round_trip(s in arb_bool_flag_shape()) {
        prop_assert_eq!(BoolFlagShape::from(&wire::BoolFlagShape::from(&s)), s);
    }

    #[test]
    fn repetition_round_trip(r in arb_repetition()) {
        prop_assert_eq!(Repetition::from(&wire::Repetition::from(&r)), r);
    }

    #[test]
    fn quantifier_round_trip(q in arb_quantifier()) {
        prop_assert_eq!(Quantifier::from(&wire::Quantifier::from(&q)), q);
    }

    #[test]
    fn stream_spec_round_trip(s in arb_stream_spec()) {
        prop_assert_eq!(StreamSpec::from(&wire::StreamSpec::from(&s)), s);
    }

    #[test]
    fn formatter_round_trip(f in arb_formatter()) {
        prop_assert_eq!(Formatter::from(&wire::Formatter::from(&f)), f);
    }

    #[test]
    fn error_kind_round_trip(k in arb_error_kind()) {
        prop_assert_eq!(ErrorKind::from(&wire::ErrorKind::from(&k)), k);
    }

    #[test]
    fn command_annotations_round_trip(a in arb_command_annotations()) {
        prop_assert_eq!(CommandAnnotations::from(&wire::CommandAnnotations::from(&a)), a);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn option_spec_round_trip(o in arb_option_spec()) {
        let tool = body_with(move |b| b.options = vec![o]);
        prop_assert_eq!(rt(&tool), tool);
    }

    #[test]
    fn positional_round_trip(p in arb_positional()) {
        let tool = body_with(move |b| b.positionals.fixed = vec![p]);
        prop_assert_eq!(rt(&tool), tool);
    }

    #[test]
    fn tail_positional_round_trip(t in arb_tail_positional()) {
        let tool = body_with(move |b| b.positionals.tail = Some(t));
        prop_assert_eq!(rt(&tool), tool);
    }

    #[test]
    fn positionals_round_trip(p in arb_positionals()) {
        let tool = body_with(move |b| b.positionals = p);
        prop_assert_eq!(rt(&tool), tool);
    }

    #[test]
    fn option_shape_round_trip(shape in arb_option_shape()) {
        let opt = OptionSpec {
            long: "opt".to_string(),
            short: None,
            aliases: Vec::new(),
            doc: Doc::default(),
            value_name: None,
            shape,
            default: None,
            required: false,
            env_var: None,
        };
        let tool = body_with(move |b| b.options = vec![opt]);
        prop_assert_eq!(rt(&tool), tool);
    }

    #[test]
    fn result_spec_round_trip(r in arb_result_spec()) {
        let tool = body_with(move |b| b.result = Some(r));
        prop_assert_eq!(rt(&tool), tool);
    }

    #[test]
    fn error_case_round_trip(e in arb_error_case()) {
        let tool = body_with(move |b| b.errors = vec![e]);
        prop_assert_eq!(rt(&tool), tool);
    }

    #[test]
    fn constraint_round_trip(c in arb_constraint()) {
        let tool = body_with(move |b| b.constraints = vec![c]);
        prop_assert_eq!(rt(&tool), tool);
    }

    #[test]
    fn command_body_round_trip(body in arb_command_body()) {
        let tool = body_with(move |b| *b = body);
        prop_assert_eq!(rt(&tool), tool);
    }

    #[test]
    fn globals_round_trip(g in arb_globals()) {
        let mut node = root("root");
        node.globals = g;
        let tool = tool_with_root(node);
        prop_assert_eq!(rt(&tool), tool);
    }

    #[test]
    fn command_node_round_trip(n in arb_command_node()) {
        let tool = tool_with_root(n);
        prop_assert_eq!(rt(&tool), tool);
    }

    #[test]
    fn command_tree_round_trip(ct in arb_command_tree()) {
        let tool = Tool {
            version: "1.0.0".to_string(),
        requires_filesystem: false,
            http_mount: None,
            commands: ct,
            schema: SchemaGraph::empty(),
        };
        prop_assert_eq!(rt(&tool), tool);
    }

    #[test]
    fn tool_round_trip(tool in arb_tool()) {
        prop_assert_eq!(rt(&tool), tool);
    }

    /// Exercises the shared `defs` / `Ref` path: an arbitrary set of named
    /// definitions plus a position that references the first one.
    #[test]
    fn tool_with_defs_round_trip(graph in schema_graph_strategy()) {
        let mut schema = SchemaGraph::empty();
        schema.defs = graph.defs.clone();
        let type_ = graph
            .defs
            .first()
            .map(|d| SchemaType::ref_to(d.id.clone()))
            .unwrap_or_else(SchemaType::string);
        let mut body = empty_body();
        body.positionals.fixed = vec![Positional {
            name: "input".to_string(),
            doc: Doc::default(),
            value_name: None,
            type_,
            default: None,
            required: true,
            accepts_stdio: false,
        }];
        let mut node = root("root");
        node.body = Some(body);
        let tool = Tool {
            version: "1.0.0".to_string(),
        requires_filesystem: false,
            http_mount: None,
            commands: CommandTree { nodes: vec![node] },
            schema,
        };
        prop_assert_eq!(rt(&tool), tool);
    }
}
