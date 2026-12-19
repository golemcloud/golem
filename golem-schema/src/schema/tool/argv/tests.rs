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

use super::{ParsedToolArguments, parse, parse_with_variables};
use crate::schema::schema_type::{
    NumericBound, NumericRestrictions, PathDirection, PathKind, PathSpec,
};
use crate::schema::tool::process::{ParsedProcessCommand, parse_command};
use crate::schema::tool::*;
use crate::schema::{SchemaGraph, SchemaType, SchemaTypeDef, SchemaValue, TypeId};
use std::collections::HashMap;
use test_r::test;

fn body() -> CommandBody {
    CommandBody {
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
        prompt_hint: None,
    }
}

fn tool(body: CommandBody) -> Tool {
    Tool {
        version: "1.0.0".into(),
        requires_filesystem: false,
        http_mount: None,
        schema: SchemaGraph::empty(),
        commands: CommandTree {
            nodes: vec![CommandNode {
                name: "example".into(),
                aliases: vec![],
                doc: Doc::default(),
                http: None,
                globals: Globals::default(),
                subcommands: vec![],
                body: Some(body),
            }],
        },
    }
}

fn positional(name: &str, type_: SchemaType) -> Positional {
    Positional {
        name: name.into(),
        type_,
        doc: Doc::default(),
        value_name: None,
        default: None,
        required: true,
        accepts_stdio: false,
    }
}

fn option(name: &str, shape: OptionShape) -> OptionSpec {
    OptionSpec {
        long: name.into(),
        short: None,
        aliases: vec![],
        doc: Doc::default(),
        value_name: None,
        shape,
        default: None,
        required: false,
        env_var: None,
    }
}

fn flag(name: &str, short: char, shape: FlagShape) -> FlagSpec {
    FlagSpec {
        long: name.into(),
        short: Some(short),
        aliases: vec![],
        doc: Doc::default(),
        shape,
        env_var: None,
    }
}

fn parsed(tool: &Tool, argv: &[&str]) -> Result<ParsedToolArguments, String> {
    parse(
        tool,
        &argv.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
    )
}

fn values(tool: &Tool, argv: &[&str]) -> Vec<SchemaValue> {
    let ParsedToolArguments::Invoke { input, .. } = parsed(tool, argv).unwrap() else {
        panic!("unexpected help")
    };
    let (_, SchemaValue::Record { fields }) = input.into_parts() else {
        panic!("not a record")
    };
    fields
}

fn optional_string(value: Option<&str>) -> SchemaValue {
    SchemaValue::Option {
        inner: value.map(|value| Box::new(SchemaValue::String(value.into()))),
    }
}

fn parsed_with(
    tool: &Tool,
    argv: &[&str],
    variables: &[(&str, &str)],
) -> Result<ParsedToolArguments, String> {
    let variables: HashMap<String, String> = variables
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    parse_with_variables(
        tool,
        &argv.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        &variables,
    )
}

fn values_with(tool: &Tool, argv: &[&str], variables: &[(&str, &str)]) -> Vec<SchemaValue> {
    let ParsedToolArguments::Invoke { input, .. } = parsed_with(tool, argv, variables).unwrap()
    else {
        panic!("unexpected help")
    };
    let (_, SchemaValue::Record { fields }) = input.into_parts() else {
        panic!("not a record")
    };
    fields
}

fn env_option(name: &str, shape: OptionShape, variable: &str) -> OptionSpec {
    let mut option = option(name, shape);
    option.env_var = Some(variable.into());
    option
}

fn string(value: &str) -> SchemaValue {
    SchemaValue::String(value.into())
}

#[test]
fn process_command_preparation_preserves_canonical_input_and_selected_io() {
    let mut command = body();
    command
        .positionals
        .fixed
        .push(positional("text", SchemaType::string()));
    command.options.push(env_option(
        "cwd",
        OptionShape::Scalar(SchemaType::string()),
        "PWD",
    ));
    let stream = StreamSpec {
        doc: Doc::default(),
        mime: vec![],
        required: false,
    };
    command.stdin = Some(stream.clone());
    command.stdout = Some(stream.clone());
    command.stderr = Some(stream);
    command.errors.push(ErrorCase {
        name: "failure".into(),
        doc: Doc::default(),
        kind: ErrorKind::RuntimeError,
        exit_code: 9,
        payload: None,
    });
    let graph = crate::try_into_schema_graph::<ProcessExitStatus>().unwrap();
    command.result = Some(ResultSpec {
        type_: graph.root.clone(),
        doc: Doc::default(),
        formatters: vec![],
        default_formatter: String::new(),
    });
    let mut tool = tool(command);
    tool.schema = graph;
    let mut child = tool.commands.nodes[0].clone();
    child.name = "run".into();
    child.aliases = vec!["r".into()];
    tool.commands.nodes[0].body = None;
    tool.commands.nodes[0].subcommands = vec![CommandIndex(1)];
    tool.commands.nodes.push(child);
    let variables = HashMap::from([("PWD".into(), "/workspace/env".into())]);
    for args in [
        vec!["r".into(), "hello world".into()],
        vec![
            "run".into(),
            "hello world".into(),
            "--cwd".into(),
            "/explicit".into(),
        ],
    ] {
        let ParsedToolArguments::Invoke {
            command_path: expected_path,
            input: expected_input,
        } = parse_with_variables(&tool, &args, &variables).unwrap()
        else {
            panic!("expected invocation")
        };
        let ParsedProcessCommand::Invoke {
            command_path,
            input,
            stdin,
            stdout,
            stderr,
            result_is_status,
            errors,
        } = parse_command(&tool, &args, &variables).unwrap()
        else {
            panic!("expected invocation")
        };
        assert_eq!(command_path, expected_path);
        assert_eq!(command_path, ["run"]);
        assert_eq!(input.graph(), expected_input.graph());
        assert_eq!(input.value(), expected_input.value());
        assert!(stdin && stdout && stderr && result_is_status);
        assert_eq!(
            errors,
            std::collections::BTreeMap::from([("failure".into(), 9)])
        );
    }
}

#[test]
fn process_command_help_and_usage_errors_match_the_canonical_parser() {
    let mut command = body();
    command
        .positionals
        .fixed
        .push(positional("text", SchemaType::string()));
    let tool = tool(command);
    let variables = HashMap::new();
    let args = vec!["--help".into()];
    let ParsedToolArguments::Help(expected) =
        parse_with_variables(&tool, &args, &variables).unwrap()
    else {
        panic!("expected help")
    };
    let ParsedProcessCommand::Help(actual) = parse_command(&tool, &args, &variables).unwrap()
    else {
        panic!("expected help")
    };
    assert_eq!(actual, expected);
    for args in [vec![], vec!["--unknown".into()]] {
        assert_eq!(
            parse_command(&tool, &args, &variables).unwrap_err(),
            parse_with_variables(&tool, &args, &variables)
                .err()
                .unwrap(),
        );
    }
}

#[test]
fn process_command_rejects_a_malformed_named_exit_status() {
    let mut tool = tool(body());
    tool.schema = crate::try_into_schema_graph::<ProcessExitStatus>().unwrap();
    tool.commands.nodes[0].body.as_mut().unwrap().result = Some(ResultSpec {
        type_: tool.schema.root.clone(),
        doc: Doc::default(),
        formatters: vec![],
        default_formatter: String::new(),
    });
    let SchemaType::Record { fields, .. } = &mut tool.schema.defs[0].body else {
        panic!("expected record")
    };
    fields[0].name = "code".into();
    let error = parse_command(&tool, &[], &HashMap::new()).unwrap_err();
    assert_eq!(
        error,
        "ProcessExitStatus must define exactly one exit_code: u8 field"
    );
}

#[test]
fn schema_directed_scalars_optional_strings_and_rejections() {
    let mut b = body();
    b.positionals.fixed = vec![
        positional("text", SchemaType::string()),
        positional("number", SchemaType::s32()),
    ];
    b.options.push(option(
        "label",
        OptionShape::Scalar(SchemaType::option(SchemaType::string())),
    ));
    let t = tool(b);
    assert_eq!(
        values(&t, &["hello world", "-17", "--label", "null"]),
        vec![
            SchemaValue::String("hello world".into()),
            SchemaValue::S32(-17),
            SchemaValue::Option {
                inner: Some(Box::new(SchemaValue::String("null".into())))
            },
        ]
    );
    assert_eq!(
        values(&t, &["x", "8"])[2],
        SchemaValue::Option { inner: None }
    );
    for args in [
        vec!["x"],
        vec!["x", "2147483648"],
        vec!["x", "2", "--unknown"],
        vec!["x", "2", "--label", "a", "--label", "b"],
    ] {
        assert!(parsed(&t, &args).is_err(), "accepted {args:?}");
    }
}

#[test]
fn subcommands_aliases_inherited_globals_and_help() {
    let mut t = tool(body());
    t.commands.nodes[0].body = None;
    t.commands.nodes[0].subcommands = vec![CommandIndex(1)];
    t.commands.nodes[0]
        .globals
        .flags
        .push(flag("verbose", 'v', FlagShape::CountFlag(Some(3))));
    let mut child = tool(body()).commands.nodes.remove(0);
    child.name = "repeat".into();
    child.aliases = vec!["r".into()];
    child
        .body
        .as_mut()
        .unwrap()
        .positionals
        .fixed
        .push(positional("value", SchemaType::string()));
    t.commands.nodes.push(child);
    let ParsedToolArguments::Invoke {
        command_path,
        input,
    } = parsed(&t, &["-vv", "r", "word"]).unwrap()
    else {
        panic!()
    };
    assert_eq!(command_path, ["repeat"]);
    assert_eq!(
        input.into_parts().1,
        SchemaValue::Record {
            fields: vec![SchemaValue::U32(2), SchemaValue::String("word".into())]
        }
    );
    for args in [vec!["--help"], vec!["repeat", "--help"]] {
        let ParsedToolArguments::Help(text) = parsed(&t, &args).unwrap() else {
            panic!()
        };
        assert!(text.contains("repeat"));
        assert!(text.contains("verbose"));
    }
    assert!(parsed(&t, &["repeat"]).is_err());
    assert!(parsed(&t, &["-vvvv", "r", "word"]).is_err());
}

#[test]
fn end_of_options_disables_help_and_subcommand_recognition() {
    let mut b = body();
    b.positionals
        .fixed
        .push(positional("value", SchemaType::string()));
    let mut t = tool(b);
    let mut child = tool(body()).commands.nodes.remove(0);
    child.name = "sub".into();
    t.commands.nodes[0].subcommands = vec![CommandIndex(1)];
    t.commands.nodes.push(child);
    assert_eq!(
        values(&t, &["--", "--help"]),
        vec![SchemaValue::String("--help".into())]
    );
    assert_eq!(
        values(&t, &["--", "sub"]),
        vec![SchemaValue::String("sub".into())]
    );
}

#[test]
fn end_of_options_preserves_fixed_values_and_requires_tail_separator() {
    let mut b = body();
    b.positionals
        .fixed
        .push(positional("value", SchemaType::string()));
    b.positionals.tail = Some(TailPositional {
        name: "rest".into(),
        doc: Doc::default(),
        value_name: None,
        item_type: SchemaType::string(),
        min: 0,
        max: None,
        separator: Some("tail".into()),
        verbatim: true,
        accepts_stdio: false,
    });
    let t = tool(b);
    assert_eq!(
        values(&t, &["--", "tail"]),
        vec![
            SchemaValue::String("tail".into()),
            SchemaValue::List { elements: vec![] }
        ]
    );
    assert_eq!(
        values(&t, &["--", "tail", "tail", "--help", "tail"]),
        vec![
            SchemaValue::String("tail".into()),
            SchemaValue::List {
                elements: vec![
                    SchemaValue::String("--help".into()),
                    SchemaValue::String("tail".into()),
                ]
            }
        ]
    );
    assert!(parsed(&t, &["--", "tail", "--help"]).is_err());
}

#[test]
fn tail_separator_is_not_recognized_before_fixed_positionals_are_filled() {
    let mut b = body();
    b.positionals
        .fixed
        .push(positional("value", SchemaType::string()));
    b.positionals.tail = Some(TailPositional {
        name: "rest".into(),
        doc: Doc::default(),
        value_name: None,
        item_type: SchemaType::string(),
        min: 1,
        max: None,
        separator: Some("tail".into()),
        verbatim: true,
        accepts_stdio: false,
    });
    let mut t = tool(b);

    assert_eq!(
        values(&t, &["tail", "tail", "item"]),
        vec![
            SchemaValue::String("tail".into()),
            SchemaValue::List {
                elements: vec![SchemaValue::String("item".into())],
            },
        ]
    );
    t.commands.nodes[0].body.as_mut().unwrap().positionals.fixed[0].default =
        Some(SchemaValue::String("fallback".into()));
    assert_eq!(
        values(&t, &["tail", "item"]),
        vec![
            SchemaValue::String("fallback".into()),
            SchemaValue::List {
                elements: vec![SchemaValue::String("item".into())]
            },
        ]
    );
}

#[test]
fn list_and_map_repetition_honor_metadata() {
    let mut b = body();
    b.options.push(option(
        "tag",
        OptionShape::RepeatableList(RepeatableListShape {
            repetition: Repetition::Either(','),
            item_type: SchemaType::string(),
        }),
    ));
    b.options.push(option(
        "set",
        OptionShape::RepeatableMap(RepeatableMapShape {
            repetition: Repetition::Repeated,
            map_type: SchemaType::map(SchemaType::string(), SchemaType::u32()),
            duplicate_key_policy: DuplicateKeyPolicy::Reject,
        }),
    ));
    let mut t = tool(b);
    assert_eq!(
        values(&t, &["--tag=a,b", "--tag", "c", "--set", "x=7"]),
        vec![
            SchemaValue::List {
                elements: vec![
                    SchemaValue::String("a".into()),
                    SchemaValue::String("b".into()),
                    SchemaValue::String("c".into())
                ]
            },
            SchemaValue::Map {
                entries: vec![(SchemaValue::String("x".into()), SchemaValue::U32(7))]
            },
        ]
    );
    assert!(parsed(&t, &["--set", "x=1", "--set", "x=2"]).is_err());
    if let OptionShape::RepeatableMap(shape) =
        &mut t.commands.nodes[0].body.as_mut().unwrap().options[1].shape
    {
        shape.duplicate_key_policy = DuplicateKeyPolicy::LastWins;
    }
    assert_eq!(
        values(&t, &["--set=x=1", "--set=x=9"])[1],
        SchemaValue::Map {
            entries: vec![(SchemaValue::String("x".into()), SchemaValue::U32(9))]
        }
    );
    if let OptionShape::RepeatableList(shape) =
        &mut t.commands.nodes[0].body.as_mut().unwrap().options[0].shape
    {
        shape.repetition = Repetition::Delimited(',');
    }
    assert!(parsed(&t, &["--tag=a", "--tag=b"]).is_err());
}

#[test]
fn defaults_bare_optional_values_and_negation() {
    let mut b = body();
    let mut o = option("color", OptionShape::OptionalScalar(SchemaType::string()));
    o.default = Some(SchemaValue::String("auto".into()));
    o.short = Some('c');
    o.aliases = vec!["colour".into()];
    b.options.push(o);
    b.flags.push(flag(
        "enabled",
        'e',
        FlagShape::BoolFlag(BoolFlagShape {
            default: true,
            negatable: true,
        }),
    ));
    let t = tool(b);
    assert_eq!(
        values(&t, &[]),
        vec![SchemaValue::String("auto".into()), SchemaValue::Bool(true)]
    );
    assert_eq!(
        values(&t, &["--color", "--no-enabled"]),
        vec![SchemaValue::String("auto".into()), SchemaValue::Bool(false)]
    );
    assert_eq!(
        values(&t, &["--colour=never"])[0],
        SchemaValue::String("never".into())
    );
    assert_eq!(
        values(&t, &["-calways"])[0],
        SchemaValue::String("always".into())
    );
}

#[test]
fn literal_flag_names_and_aliases_win_over_generated_negation() {
    for reversed in [false, true] {
        for alias in [false, true] {
            let mut b = body();
            b.flags.push(flag(
                "foo",
                'f',
                FlagShape::BoolFlag(BoolFlagShape {
                    default: true,
                    negatable: true,
                }),
            ));
            let mut literal = flag(
                if alias { "other" } else { "no-foo" },
                'n',
                FlagShape::CountFlag(None),
            );
            if alias {
                literal.aliases.push("no-foo".into());
            }
            b.flags.push(literal);
            let mut expected = vec![SchemaValue::Bool(true), SchemaValue::U32(1)];
            if reversed {
                b.flags.reverse();
                expected.reverse();
            }
            assert_eq!(values(&tool(b), &["--no-foo"]), expected);
        }
    }
}

#[test]
fn tail_separator_verbatim_and_cardinality() {
    let mut b = body();
    b.positionals.tail = Some(TailPositional {
        name: "files".into(),
        doc: Doc::default(),
        value_name: None,
        item_type: SchemaType::string(),
        min: 1,
        max: Some(2),
        separator: Some("::".into()),
        verbatim: true,
        accepts_stdio: false,
    });
    let t = tool(b);
    assert_eq!(
        values(&t, &["::", "--help"]),
        vec![SchemaValue::List {
            elements: vec![SchemaValue::String("--help".into())]
        }]
    );
    for args in [vec![], vec!["file"], vec!["::", "a", "b", "c"]] {
        assert!(parsed(&t, &args).is_err());
    }
}

#[test]
fn declared_separators_take_precedence_over_generated_syntax() {
    for separator in ["--help", "-h", "--", "tail", "::"] {
        for verbatim in [false, true] {
            let mut b = body();
            b.positionals.tail = Some(TailPositional {
                name: "files".into(),
                doc: Doc::default(),
                value_name: None,
                item_type: SchemaType::string(),
                min: 1,
                max: None,
                separator: Some(separator.into()),
                verbatim,
                accepts_stdio: false,
            });
            b.flags
                .push(flag("verbose", 'v', FlagShape::CountFlag(None)));
            let t = tool(b);
            let items = if verbatim {
                vec!["-v", "item"]
            } else {
                vec!["item"]
            };
            assert_eq!(
                values(&t, &[separator, "-v", "item"]),
                vec![
                    SchemaValue::List {
                        elements: items
                            .into_iter()
                            .map(|s| SchemaValue::String(s.into()))
                            .collect()
                    },
                    SchemaValue::U32(if verbatim { 0 } else { 1 }),
                ],
                "separator={separator:?}, verbatim={verbatim}",
            );
        }
    }
}

#[test]
fn declared_help_option_and_its_value_are_not_generated_help() {
    let mut b = body();
    let mut help = option(
        "manual",
        OptionShape::Scalar(SchemaType::option(SchemaType::string())),
    );
    help.aliases.push("help".into());
    help.short = Some('h');
    b.options.push(help);
    b.flags
        .push(flag("verbose", 'v', FlagShape::CountFlag(None)));
    let t = tool(b);
    for argv in [vec!["--help", "--help", "-v"], vec!["-vh--help"]] {
        assert_eq!(
            values(&t, &argv),
            vec![
                SchemaValue::Option {
                    inner: Some(Box::new(SchemaValue::String("--help".into())))
                },
                SchemaValue::U32(1),
            ]
        );
    }
}

#[test]
fn declared_numeric_short_flag_takes_precedence_over_negative_positional_syntax() {
    for short in ('0'..='9').chain(['.', '-', 'λ']) {
        let mut b = body();
        b.flags
            .push(flag("count", short, FlagShape::CountFlag(None)));
        let t = tool(b);
        assert_eq!(
            values(&t, &[&format!("-{short}")]),
            vec![SchemaValue::U32(1)]
        );
        assert_eq!(
            values(&t, &[&format!("-{short}{short}")]),
            vec![SchemaValue::U32(2)]
        );
    }
}

#[test]
fn numeric_short_declarations_and_negative_values_are_unambiguous() {
    let mut b = body();
    b.positionals
        .fixed
        .push(positional("value", SchemaType::s32()));
    b.flags.push(flag("one", '1', FlagShape::CountFlag(None)));
    let t = tool(b);
    for (args, value, count) in [
        (vec!["-2"], -2, 0),
        (vec!["-1", "-2"], -2, 1),
        (vec!["--", "-1"], -1, 0),
        (vec!["-11", "--", "-1"], -1, 2),
    ] {
        assert_eq!(
            values(&t, &args),
            vec![SchemaValue::S32(value), SchemaValue::U32(count)]
        );
    }
    assert!(parsed(&t, &["-1"]).is_err());
    assert!(matches!(
        parsed(&t, &["-1h"]).unwrap(),
        ParsedToolArguments::Help(_)
    ));

    let mut t = t;
    let mut factor = option("factor", OptionShape::Scalar(SchemaType::s32()));
    factor.short = Some('2');
    factor.required = true;
    t.commands.nodes[0]
        .body
        .as_mut()
        .unwrap()
        .options
        .push(factor);
    for args in [
        vec!["-12-7", "-3"],
        vec!["-1", "-2", "-7", "-3"],
        vec!["-1", "--factor=-7", "-3"],
    ] {
        assert_eq!(
            values(&t, &args),
            vec![
                SchemaValue::S32(-3),
                SchemaValue::S32(-7),
                SchemaValue::U32(1)
            ]
        );
    }
    assert_eq!(
        values(&t, &["--factor", "-2", "-3"]),
        vec![
            SchemaValue::S32(-3),
            SchemaValue::S32(-2),
            SchemaValue::U32(0)
        ]
    );
}

#[test]
fn constraints_reject_conflicting_flags() {
    let mut b = body();
    b.flags = vec![
        flag(
            "left",
            'l',
            FlagShape::BoolFlag(BoolFlagShape {
                default: false,
                negatable: false,
            }),
        ),
        flag(
            "right",
            'r',
            FlagShape::BoolFlag(BoolFlagShape {
                default: false,
                negatable: false,
            }),
        ),
    ];
    b.constraints.push(Constraint::Forbids(ForbidsC {
        lhs_quant: Quantifier::All,
        lhs: vec![Ref::Present("left".into())],
        rhs: vec![Ref::Present("right".into())],
    }));
    let t = tool(b);
    assert!(parsed(&t, &["--left"]).is_ok());
    assert!(parsed(&t, &["-lr"]).is_err());
}

#[test]
fn tool_metadata_cannot_read_the_callers_environment() {
    let mut b = body();
    let mut o = option(
        "value",
        OptionShape::Scalar(SchemaType::option(SchemaType::string())),
    );
    o.env_var = Some("PATH".into());
    b.options.push(o);
    let mut f = flag("verbose", 'v', FlagShape::CountFlag(Some(3)));
    f.env_var = Some("PATH".into());
    b.flags.push(f);
    let t = tool(b);
    assert_eq!(
        values(&t, &[]),
        vec![SchemaValue::Option { inner: None }, SchemaValue::U32(0)]
    );
    assert_eq!(
        values(&t, &["--value", "explicit", "-v"]),
        vec![
            SchemaValue::Option {
                inner: Some(Box::new(SchemaValue::String("explicit".into())))
            },
            SchemaValue::U32(1),
        ]
    );
    let ParsedToolArguments::Help(help) = parsed(&t, &["--help"]).unwrap() else {
        panic!()
    };
    assert!(!help.contains("PATH"));
}

#[test]
fn optional_arguments_declared_with_a_plain_type_can_be_omitted_or_supplied() {
    let mut b = body();
    let mut directory = positional("directory", SchemaType::string());
    directory.required = false;
    b.positionals.fixed = vec![directory];
    b.options.push(option(
        "initial-branch",
        OptionShape::Scalar(SchemaType::string()),
    ));
    let t = tool(b);
    for (args, directory, initial_branch) in [
        (vec![], None, None),
        (vec!["repo"], Some("repo"), None),
        (vec!["--initial-branch", "main"], None, Some("main")),
        (
            vec!["--initial-branch", "main", "repo"],
            Some("repo"),
            Some("main"),
        ),
    ] {
        assert_eq!(
            values(&t, &args),
            vec![optional_string(directory), optional_string(initial_branch)],
            "{args:?}"
        );
    }
}

#[test]
fn inherited_global_and_optional_scalar_options_with_a_plain_type_are_optional() {
    let mut t = tool(body());
    t.commands.nodes[0].body = None;
    t.commands.nodes[0].subcommands = vec![CommandIndex(1)];
    t.commands.nodes[0]
        .globals
        .options
        .push(option("profile", OptionShape::Scalar(SchemaType::string())));
    let mut child = tool(body()).commands.nodes.remove(0);
    child.name = "show".into();
    child.body.as_mut().unwrap().options.push(option(
        "color",
        OptionShape::OptionalScalar(SchemaType::string()),
    ));
    t.commands.nodes.push(child);
    for (args, profile, color) in [
        (vec!["show"], None, None),
        (vec!["--profile", "dev", "show"], Some("dev"), None),
        (vec!["show", "--profile", "dev"], Some("dev"), None),
        (vec!["show", "--color=always"], None, Some("always")),
    ] {
        assert_eq!(
            values(&t, &args),
            vec![optional_string(profile), optional_string(color)],
            "{args:?}"
        );
    }
    // A bare optional-scalar option still needs a declared bare-value default.
    let bare = parsed(&t, &["show", "--color"]).err();
    assert!(
        bare.as_deref()
            .is_some_and(|e| e.contains("bare-value default")),
        "{bare:?}"
    );
}

#[test]
fn constraints_see_an_omitted_optional_argument_with_a_plain_type_as_absent() {
    let mut b = body();
    let mut from = positional("from", SchemaType::string());
    from.required = false;
    b.positionals.fixed = vec![from];
    b.options
        .push(option("author", OptionShape::Scalar(SchemaType::string())));
    b.constraints.push(Constraint::Forbids(ForbidsC {
        lhs_quant: Quantifier::All,
        lhs: vec![Ref::Present("author".into())],
        rhs: vec![Ref::Present("from".into())],
    }));
    let t = tool(b);
    for args in [vec![], vec!["HEAD"], vec!["--author", "Ada"]] {
        assert_eq!(parsed(&t, &args).err(), None, "{args:?}");
    }
    let both = parsed(&t, &["--author", "Ada", "HEAD"]).err();
    assert!(
        both.as_deref().is_some_and(|e| e.contains("constraint")),
        "{both:?}"
    );
}

#[test]
fn an_option_left_out_takes_the_value_of_its_declared_variable() {
    let mut b = body();
    b.options.push(env_option(
        "cwd",
        OptionShape::Scalar(SchemaType::string()),
        "PWD",
    ));
    b.options.push(env_option(
        "color",
        OptionShape::OptionalScalar(SchemaType::string()),
        "COLOR",
    ));
    let t = tool(b);
    for (variables, cwd, color) in [
        (vec![], None, None),
        (vec![("OTHER", "/elsewhere")], None, None),
        (vec![("PWD", "/work/repo")], Some("/work/repo"), None),
        (
            vec![("PWD", "/work/repo"), ("COLOR", "always")],
            Some("/work/repo"),
            Some("always"),
        ),
    ] {
        assert_eq!(
            values_with(&t, &[], &variables),
            vec![optional_string(cwd), optional_string(color)],
            "{variables:?}"
        );
    }
}

#[test]
fn the_command_line_wins_over_a_variable_and_a_variable_over_the_default() {
    let mut b = body();
    let mut cwd = env_option("cwd", OptionShape::Scalar(SchemaType::string()), "PWD");
    cwd.default = Some(string("/"));
    b.options.push(cwd);
    let t = tool(b);
    for (args, variables, expected) in [
        (vec![], vec![], "/"),
        (vec![], vec![("PWD", "/work")], "/work"),
        (vec!["--cwd", "/x"], vec![("PWD", "/work")], "/x"),
        (vec!["--cwd=/x"], vec![], "/x"),
    ] {
        assert_eq!(
            values_with(&t, &args, &variables),
            vec![string(expected)],
            "{args:?} {variables:?}"
        );
    }
}

#[test]
fn a_variable_satisfies_a_required_option() {
    let mut b = body();
    let mut region = env_option(
        "region",
        OptionShape::Scalar(SchemaType::string()),
        "REGION",
    );
    region.required = true;
    b.options.push(region);
    let t = tool(b);
    let missing = parsed_with(&t, &[], &[]).err();
    assert!(
        missing
            .as_deref()
            .is_some_and(|e| e.contains("missing required option --region")),
        "{missing:?}"
    );
    assert_eq!(
        values_with(&t, &[], &[("REGION", "eu")]),
        vec![string("eu")]
    );
}

#[test]
fn a_repeatable_option_splits_the_value_of_a_variable_by_its_delimiter() {
    let mut b = body();
    b.options.push(env_option(
        "tags",
        OptionShape::RepeatableList(RepeatableListShape {
            repetition: Repetition::Delimited(','),
            item_type: SchemaType::string(),
        }),
        "TAGS",
    ));
    let t = tool(b);
    let list = |items: &[&str]| SchemaValue::List {
        elements: items.iter().map(|item| string(item)).collect(),
    };
    assert_eq!(values_with(&t, &[], &[]), vec![list(&[])]);
    assert_eq!(
        values_with(&t, &[], &[("TAGS", "a,b")]),
        vec![list(&["a", "b"])]
    );
    assert_eq!(
        values_with(&t, &["--tags", "x"], &[("TAGS", "a,b")]),
        vec![list(&["x"])]
    );
}

#[test]
fn an_inherited_global_option_takes_a_variable_below_a_subcommand() {
    let mut t = tool(body());
    t.commands.nodes[0].body = None;
    t.commands.nodes[0].subcommands = vec![CommandIndex(1)];
    let mut directories = option(
        "working-directory",
        OptionShape::RepeatableList(RepeatableListShape {
            repetition: Repetition::Repeated,
            item_type: SchemaType::string(),
        }),
    );
    directories.short = Some('C');
    let mut cwd = env_option("cwd", OptionShape::Scalar(SchemaType::string()), "PWD");
    cwd.default = Some(string("/"));
    t.commands.nodes[0].globals.options = vec![directories, cwd];
    let mut child = tool(body()).commands.nodes.remove(0);
    child.name = "status".into();
    t.commands.nodes.push(child);
    let list = |items: &[&str]| SchemaValue::List {
        elements: items.iter().map(|item| string(item)).collect(),
    };
    for (args, variables, directories, cwd) in [
        (vec!["status"], vec![], vec![], "/"),
        (
            vec!["status"],
            vec![("PWD", "/work/repo")],
            vec![],
            "/work/repo",
        ),
        (
            vec!["-C", "repo", "status"],
            vec![("PWD", "/work")],
            vec!["repo"],
            "/work",
        ),
        (
            vec!["status", "--cwd", "/x"],
            vec![("PWD", "/work")],
            vec![],
            "/x",
        ),
    ] {
        assert_eq!(
            values_with(&t, &args, &variables),
            vec![list(&directories), string(cwd)],
            "{args:?} {variables:?}"
        );
    }
}

#[test]
fn flags_take_the_usual_words_and_counts_from_variables() {
    let mut b = body();
    let mut verbose = flag(
        "verbose",
        'v',
        FlagShape::BoolFlag(BoolFlagShape {
            default: false,
            negatable: false,
        }),
    );
    verbose.env_var = Some("VERBOSE".into());
    let mut level = flag("level", 'l', FlagShape::CountFlag(Some(3)));
    level.env_var = Some("LEVEL".into());
    b.flags = vec![verbose, level];
    let t = tool(b);
    for (args, variables, verbose, level) in [
        (vec![], vec![], false, 0),
        (vec![], vec![("VERBOSE", "true"), ("LEVEL", "2")], true, 2),
        (vec![], vec![("VERBOSE", "FALSE")], false, 0),
        (vec!["--verbose"], vec![("VERBOSE", "false")], true, 0),
        (vec!["-l"], vec![("LEVEL", "3")], false, 1),
    ] {
        assert_eq!(
            values_with(&t, &args, &variables),
            vec![SchemaValue::Bool(verbose), SchemaValue::U32(level)],
            "{args:?} {variables:?}"
        );
    }
    for (words, verbose) in [
        (["1", "true", "yes", "on", "y", "t", "YES", "On"], true),
        (["0", "false", "no", "off", "n", "f", "NO", "Off"], false),
    ] {
        for word in words {
            assert_eq!(
                values_with(&t, &[], &[("VERBOSE", word)])[0],
                SchemaValue::Bool(verbose),
                "VERBOSE={word}"
            );
        }
    }
    for (variable, value, flag) in [
        ("VERBOSE", "maybe", "--verbose"),
        ("VERBOSE", "2", "--verbose"),
        ("VERBOSE", "", "--verbose"),
        ("VERBOSE", " yes", "--verbose"),
        ("LEVEL", "4", "--level"),
        ("LEVEL", "many", "--level"),
    ] {
        let error = parsed_with(&t, &[], &[(variable, value)]).err();
        assert!(
            error
                .as_deref()
                .is_some_and(|e| e.contains(flag) && e.contains(variable)),
            "{variable}={value:?}: {error:?}"
        );
    }
}

#[test]
fn a_value_from_a_variable_that_does_not_decode_names_the_option_and_the_variable() {
    let mut b = body();
    b.options.push(env_option(
        "count",
        OptionShape::Scalar(SchemaType::s32()),
        "COUNT",
    ));
    let t = tool(b);
    assert_eq!(
        values_with(&t, &[], &[("COUNT", "7")]),
        vec![SchemaValue::Option {
            inner: Some(Box::new(SchemaValue::S32(7)))
        }]
    );
    let error = parsed_with(&t, &[], &[("COUNT", "seven")]).err();
    assert!(
        error
            .as_deref()
            .is_some_and(|e| e.contains("--count") && e.contains("COUNT")),
        "{error:?}"
    );
    // The same bad value on the command line is not blamed on a variable.
    let error = parsed_with(&t, &["--count", "seven"], &[("COUNT", "7")]).err();
    assert!(
        error.as_deref().is_some_and(|e| !e.contains("COUNT")),
        "{error:?}"
    );
}

#[test]
fn a_variable_that_is_set_to_the_empty_text_is_used() {
    let mut b = body();
    let mut label = env_option("label", OptionShape::Scalar(SchemaType::string()), "LABEL");
    label.default = Some(string("unnamed"));
    b.options.push(label);
    let t = tool(b);
    assert_eq!(values_with(&t, &[], &[]), vec![string("unnamed")]);
    assert_eq!(values_with(&t, &[], &[("LABEL", "")]), vec![string("")]);
}

#[test]
fn a_value_from_a_variable_counts_as_given_for_constraints() {
    let mut b = body();
    b.options.push(env_option(
        "token",
        OptionShape::Scalar(SchemaType::string()),
        "TOKEN",
    ));
    b.options.push(option(
        "token-file",
        OptionShape::Scalar(SchemaType::string()),
    ));
    b.constraints.push(Constraint::Forbids(ForbidsC {
        lhs_quant: Quantifier::All,
        lhs: vec![Ref::Present("token".into())],
        rhs: vec![Ref::Present("token-file".into())],
    }));
    let t = tool(b);
    assert_eq!(
        parsed_with(&t, &["--token-file", "f"], &[]).err(),
        None,
        "no variable"
    );
    assert_eq!(
        parsed_with(&t, &[], &[("TOKEN", "t")]).err(),
        None,
        "only the variable"
    );
    let both = parsed_with(&t, &["--token-file", "f"], &[("TOKEN", "t")]).err();
    assert!(
        both.as_deref().is_some_and(|e| e.contains("constraint")),
        "{both:?}"
    );
}

#[test]
fn sixty_four_bit_integers_are_written_as_plain_numbers() {
    let mut b = body();
    b.positionals.fixed = vec![
        positional("offset", SchemaType::u64()),
        positional("delta", SchemaType::s64()),
    ];
    b.options
        .push(option("limit", OptionShape::Scalar(SchemaType::u64())));
    let t = tool(b);
    assert_eq!(
        values(&t, &["201", "-5", "--limit", "18446744073709551615"]),
        vec![
            SchemaValue::U64(201),
            SchemaValue::S64(-5),
            SchemaValue::Option {
                inner: Some(Box::new(SchemaValue::U64(u64::MAX)))
            },
        ]
    );
    // The quoted form, a 64-bit integer's canonical JSON, still parses.
    assert_eq!(
        values(&t, &["\"201\"", "\"-5\""])[..2],
        [SchemaValue::U64(201), SchemaValue::S64(-5)]
    );
    for args in [
        vec!["18446744073709551616", "0"],
        vec!["0", "9223372036854775808"],
        vec!["-1", "0"],
        vec!["1.5", "0"],
        vec!["many", "0"],
        vec!["007", "0"],
    ] {
        assert!(parsed(&t, &args).is_err(), "accepted {args:?}");
    }
}

#[test]
fn an_enum_value_is_accepted_in_any_letter_case() {
    let mode = || SchemaType::r#enum(vec!["Literal".into(), "Regex".into()]);
    let mut b = body();
    b.positionals.fixed = vec![positional("mode", mode())];
    b.options
        .push(option("fallback", OptionShape::Scalar(mode())));
    b.options.push(option(
        "also",
        OptionShape::RepeatableList(RepeatableListShape {
            repetition: Repetition::Delimited(','),
            item_type: mode(),
        }),
    ));
    let t = tool(b);
    let exact = values(
        &t,
        &["Regex", "--fallback", "Literal", "--also", "Literal,Regex"],
    );
    for args in [
        vec!["regex", "--fallback", "literal", "--also", "literal,regex"],
        vec!["REGEX", "--fallback", "LITERAL", "--also", "LiTeRaL,rEgEx"],
    ] {
        assert_eq!(values(&t, &args), exact, "{args:?}");
    }
    for args in [
        vec!["rege"],
        vec!["regexp"],
        vec!["Regex", "--fallback", "lit"],
    ] {
        assert!(parsed(&t, &args).is_err(), "accepted {args:?}");
    }

    // The exact spelling wins, and text that is equal to two cases names neither.
    let mut b = body();
    b.positionals.fixed = vec![positional(
        "unit",
        SchemaType::r#enum(vec!["m".into(), "M".into(), "Kb".into(), "kB".into()]),
    )];
    let t = tool(b);
    assert_eq!(values(&t, &["m"]), vec![SchemaValue::Enum { case: 0 }]);
    assert_eq!(values(&t, &["M"]), vec![SchemaValue::Enum { case: 1 }]);
    assert_eq!(values(&t, &["kB"]), vec![SchemaValue::Enum { case: 3 }]);
    for args in [vec!["kb"], vec!["KB"]] {
        assert!(parsed(&t, &args).is_err(), "accepted {args:?}");
    }
}

#[test]
fn help_lists_the_arguments_and_the_values_of_an_enum() {
    let mode = || SchemaType::r#enum(vec!["Literal".into(), "Regex".into()]);
    let mut b = body();
    let mut path = positional("path", SchemaType::string());
    path.doc.summary = "Root file or directory".into();
    path.value_name = Some("FILE".into());
    let mut depth = positional("depth", SchemaType::u32());
    depth.default = Some(SchemaValue::U32(3));
    let mut search_mode = positional("mode", SchemaType::ref_to(TypeId::from("search-mode")));
    search_mode.required = false;
    search_mode.doc.summary = "How the pattern is read".into();
    b.positionals.fixed = vec![path, search_mode, depth];
    b.positionals.tail = Some(TailPositional {
        name: "globs".into(),
        doc: Doc::default(),
        value_name: None,
        item_type: SchemaType::string(),
        min: 0,
        max: None,
        separator: None,
        verbatim: false,
        accepts_stdio: false,
    });
    let mut on_error = option("on-error", OptionShape::Scalar(SchemaType::option(mode())));
    on_error.doc.summary = "Mode after a bad pattern".into();
    b.options.push(on_error);
    b.options.push(option(
        "also",
        OptionShape::RepeatableList(RepeatableListShape {
            repetition: Repetition::Delimited(','),
            item_type: mode(),
        }),
    ));
    b.options
        .push(option("label", OptionShape::Scalar(SchemaType::string())));
    let mut t = tool(b);
    t.schema.defs.push(SchemaTypeDef {
        id: TypeId::from("search-mode"),
        name: None,
        body: mode(),
    });
    let ParsedToolArguments::Help(help) = parsed(&t, &["--help"]).unwrap() else {
        panic!()
    };
    // One space between words, so that the column widths are not a part of the test.
    let lines: Vec<String> = help
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    let position = |line: &str| {
        lines
            .iter()
            .position(|l| l == line)
            .unwrap_or_else(|| panic!("no line {line:?} in:\n{help}"))
    };
    let arguments = position("Arguments:");
    assert!(arguments < position("Options:"), "{help}");
    // The names have the form of the usage line: a value name, an optional argument, a default.
    assert!(
        lines[0].ends_with("<FILE> [mode] [depth] [globs]..."),
        "{help}"
    );
    assert_eq!(position("<FILE> Root file or directory"), arguments + 1);
    assert_eq!(
        position("[mode] How the pattern is read [possible values: Literal, Regex]"),
        arguments + 2
    );
    assert_eq!(position("[depth]"), arguments + 3);
    assert_eq!(position("[globs]..."), arguments + 4);
    position("--on-error <VALUE> Mode after a bad pattern [possible values: Literal, Regex]");
    position("--also <VALUE> [possible values: Literal, Regex]");
    position("--label <VALUE>");
    // An argument with no text has no spaces after its name.
    assert!(help.lines().any(|line| line == "  [globs]..."), "{help}");

    let mut b = body();
    b.options
        .push(option("label", OptionShape::Scalar(SchemaType::string())));
    let ParsedToolArguments::Help(help) = parsed(&tool(b), &["--help"]).unwrap() else {
        panic!()
    };
    assert!(!help.contains("Arguments:"), "{help}");

    // A type that contains itself through an option has no values to list.
    let mut b = body();
    b.positionals.fixed = vec![positional(
        "chain",
        SchemaType::ref_to(TypeId::from("chain")),
    )];
    let mut t = tool(b);
    t.schema.defs.push(SchemaTypeDef {
        id: TypeId::from("chain"),
        name: None,
        body: SchemaType::option(SchemaType::ref_to(TypeId::from("chain"))),
    });
    let ParsedToolArguments::Help(help) = parsed(&t, &["--help"]).unwrap() else {
        panic!()
    };
    assert!(help.lines().any(|line| line == "  <chain>"), "{help}");
}

/// A command shaped like `node`, `tsc` or `python`: a `--cwd` option, a flag, and a verbatim
/// tail after `--` as its only positional surface.
fn implicit_tail_body(min: u32, max: Option<u32>) -> CommandBody {
    let mut b = body();
    let mut cwd = option("cwd", OptionShape::Scalar(SchemaType::string()));
    cwd.short = Some('c');
    cwd.default = Some(SchemaValue::String("/workspace".into()));
    b.options.push(cwd);
    b.flags
        .push(flag("verbose", 'v', FlagShape::CountFlag(None)));
    b.positionals.tail = Some(TailPositional {
        name: "args".into(),
        doc: Doc::default(),
        value_name: None,
        item_type: SchemaType::string(),
        min,
        max,
        separator: Some("--".into()),
        verbatim: true,
        accepts_stdio: false,
    });
    b
}

fn strings(items: &[&str]) -> SchemaValue {
    SchemaValue::List {
        elements: items
            .iter()
            .map(|item| SchemaValue::String(item.to_string()))
            .collect(),
    }
}

#[test]
fn a_verbatim_dash_dash_tail_starts_at_the_first_token_that_is_not_the_commands() {
    let t = tool(implicit_tail_body(0, None));
    let cases: Vec<(Vec<&str>, &str, u32, Vec<&str>)> = vec![
        (vec![], "/workspace", 0, vec![]),
        (vec!["--"], "/workspace", 0, vec![]),
        (vec!["fib.ts"], "/workspace", 0, vec!["fib.ts"]),
        (
            vec!["--noEmit", "fib.ts"],
            "/workspace",
            0,
            vec!["--noEmit", "fib.ts"],
        ),
        (
            vec!["-e", "console.log(1)"],
            "/workspace",
            0,
            vec!["-e", "console.log(1)"],
        ),
        (vec!["--cwd", "/p", "fib.ts"], "/p", 0, vec!["fib.ts"]),
        (vec!["-vc/p", "-v", "x"], "/p", 2, vec!["x"]),
        (
            vec!["--cwd=/p", "fib.ts", "--cwd", "/q", "-v", "--help", "--"],
            "/p",
            0,
            vec!["fib.ts", "--cwd", "/q", "-v", "--help", "--"],
        ),
        // A cluster with a character the command does not declare is not the command's.
        (vec!["-v", "-vx", "-v"], "/workspace", 1, vec!["-vx", "-v"]),
        (vec!["-", "-1"], "/workspace", 0, vec!["-", "-1"]),
        (
            vec!["-v", "--", "--cwd", "/q"],
            "/workspace",
            1,
            vec!["--cwd", "/q"],
        ),
        (vec!["--", "--"], "/workspace", 0, vec!["--"]),
    ];
    for (args, cwd, verbose, tail) in cases {
        assert_eq!(
            values(&t, &args),
            vec![
                strings(&tail),
                SchemaValue::String(cwd.into()),
                SchemaValue::U32(verbose),
            ],
            "{args:?}"
        );
    }
    for args in [
        vec!["--help"],
        vec!["-h"],
        vec!["-v", "-vh"],
        vec!["-v", "--help", "x"],
    ] {
        assert!(
            matches!(parsed(&t, &args), Ok(ParsedToolArguments::Help(_))),
            "{args:?}"
        );
    }
    assert!(parsed(&t, &["--cwd"]).is_err());
    assert!(parsed(&t, &["--verbose=2", "x"]).is_err());

    let t = tool(implicit_tail_body(1, Some(2)));
    for args in [vec![], vec!["--"], vec!["-v"], vec!["a", "b", "c"]] {
        assert!(parsed(&t, &args).is_err(), "{args:?}");
    }
    assert_eq!(values(&t, &["a", "b"])[0], strings(&["a", "b"]));
}

#[test]
fn a_leaf_subcommand_with_a_verbatim_dash_dash_tail_starts_it_without_the_separator() {
    let mut t = tool(implicit_tail_body(0, None));
    let mut run = t.commands.nodes[0].clone();
    run.name = "run".into();
    t.commands.nodes[0].body = None;
    t.commands.nodes[0].subcommands = vec![CommandIndex(1)];
    t.commands.nodes[0].globals.flags.push(flag(
        "quiet",
        'q',
        FlagShape::BoolFlag(BoolFlagShape {
            default: false,
            negatable: false,
        }),
    ));
    t.commands.nodes.push(run);
    let ParsedToolArguments::Invoke {
        command_path,
        input,
    } = parsed(&t, &["-q", "run", "-qv", "script.py", "-q", "run"]).unwrap()
    else {
        panic!("unexpected help")
    };
    assert_eq!(command_path, vec!["run".to_string()]);
    let (_, SchemaValue::Record { fields }) = input.into_parts() else {
        panic!("not a record")
    };
    assert_eq!(
        fields,
        vec![
            SchemaValue::Bool(true),
            strings(&["script.py", "-q", "run"]),
            SchemaValue::String("/workspace".into()),
            SchemaValue::U32(1),
        ]
    );
    // The root has a subcommand, so a token there is no tail.
    assert!(parsed(&t, &["script.py"]).is_err());
}

/// A change to the tool that `implicit_tail_body` describes.
type ShapeChange = fn(&mut Tool);

#[test]
fn other_tail_shapes_still_require_their_separator() {
    let shapes: [(&str, ShapeChange); 4] = [
        ("a verbatim tail after another separator", |t| {
            tail_of(t).separator = Some("::".into())
        }),
        ("a tail that is not verbatim", |t| {
            tail_of(t).verbatim = false
        }),
        ("a fixed positional before the tail", |t| {
            let mut p = positional("file", SchemaType::string());
            p.required = false;
            t.commands.nodes[0]
                .body
                .as_mut()
                .unwrap()
                .positionals
                .fixed
                .push(p);
        }),
        ("a subcommand beside the body", |t| {
            let mut child = t.commands.nodes[0].clone();
            child.name = "sub".into();
            t.commands.nodes[0].subcommands = vec![CommandIndex(1)];
            t.commands.nodes.push(child);
        }),
    ];
    for (shape, change) in shapes {
        let mut t = tool(implicit_tail_body(0, None));
        change(&mut t);
        assert!(parsed(&t, &["--unknown"]).is_err(), "{shape}");
        let ParsedToolArguments::Help(help) = parsed(&t, &["--help"]).unwrap() else {
            panic!("{shape}")
        };
        assert!(!help.contains("[--]"), "{shape}: {help}");
        assert!(
            !help.contains("not an option of this command"),
            "{shape}: {help}"
        );
    }
    let mut t = tool(implicit_tail_body(0, None));
    tail_of(&mut t).verbatim = false;
    let error = match parsed(&t, &["-v", "x"]) {
        Err(error) => error,
        Ok(_) => panic!("a tail that is not verbatim needs its separator"),
    };
    assert_eq!(error, "expected tail separator \"--\"");
}

fn tail_of(t: &mut Tool) -> &mut TailPositional {
    t.commands.nodes[0]
        .body
        .as_mut()
        .unwrap()
        .positionals
        .tail
        .as_mut()
        .unwrap()
}

#[test]
fn help_shows_an_optional_dash_dash_separator() {
    let mut b = implicit_tail_body(0, None);
    b.positionals.tail.as_mut().unwrap().doc.summary = "Program arguments.".into();
    let ParsedToolArguments::Help(help) = parsed(&tool(b), &["--help"]).unwrap() else {
        panic!()
    };
    let first = help.lines().next().unwrap();
    assert_eq!(first, "Usage: example [OPTIONS] [--] [args]...", "{help}");
    assert!(
        help.lines().any(|line| line.split_whitespace().collect::<Vec<_>>().join(" ")
            == "[args]... Program arguments. [starts at the first argument that is not an option of this command, or after --]"),
        "{help}"
    );

    let mut t = tool(implicit_tail_body(0, None));
    tail_of(&mut t).verbatim = false;
    let ParsedToolArguments::Help(help) = parsed(&t, &["--help"]).unwrap() else {
        panic!()
    };
    assert_eq!(
        help.lines().next().unwrap(),
        "Usage: example [OPTIONS] -- [args]...",
        "{help}"
    );
}

fn conformance_doc(summary: &str) -> Doc {
    Doc {
        summary: summary.into(),
        ..Doc::default()
    }
}

fn conformance_option(
    name: &str,
    short: Option<char>,
    shape: OptionShape,
    summary: &str,
) -> OptionSpec {
    OptionSpec {
        short,
        doc: conformance_doc(summary),
        ..option(name, shape)
    }
}

fn conformance_flag(name: &str, short: Option<char>, shape: FlagShape, summary: &str) -> FlagSpec {
    FlagSpec {
        long: name.into(),
        short,
        aliases: vec![],
        doc: conformance_doc(summary),
        shape,
        env_var: None,
    }
}

fn bool_shape(default: bool, negatable: bool) -> FlagShape {
    FlagShape::BoolFlag(BoolFlagShape { default, negatable })
}

fn conformance_positional(
    name: &str,
    type_: SchemaType,
    required: bool,
    summary: &str,
) -> Positional {
    Positional {
        required,
        doc: conformance_doc(summary),
        ..positional(name, type_)
    }
}

fn conformance_tail(name: &str, max: Option<u32>, verbatim: bool, summary: &str) -> TailPositional {
    TailPositional {
        name: name.into(),
        doc: conformance_doc(summary),
        value_name: None,
        item_type: SchemaType::string(),
        min: 0,
        max,
        separator: Some("--".into()),
        verbatim,
        accepts_stdio: false,
    }
}

fn conformance_node(name: &str, summary: &str, body: Option<CommandBody>) -> CommandNode {
    CommandNode {
        name: name.into(),
        aliases: vec![],
        doc: conformance_doc(summary),
        http: None,
        globals: Globals::default(),
        subcommands: vec![],
        body,
    }
}

/// The fixtures of test-data/tool-argv-conformance/v1.json, built as its `fixtures` describe them.
fn conformance_tool(fixture: &str) -> Tool {
    let string = SchemaType::string;
    let mut b = body();
    let nodes = match fixture {
        "deploy" => {
            b.positionals.fixed = vec![
                conformance_positional("target", string(), true, "Where to deploy"),
                conformance_positional("artifact", string(), false, "Artifact to deploy"),
            ];
            let mut profile = conformance_option(
                "profile",
                Some('p'),
                OptionShape::Scalar(SchemaType::r#enum(vec!["debug".into(), "release".into()])),
                "Build profile",
            );
            profile.default = Some(SchemaValue::Enum { case: 0 });
            let mut color = conformance_option(
                "color",
                None,
                OptionShape::OptionalScalar(string()),
                "Colour output",
            );
            color.value_name = Some("WHEN".into());
            color.default = Some(SchemaValue::String("always".into()));
            let mut output = conformance_option(
                "output",
                Some('o'),
                OptionShape::Scalar(string()),
                "Output file",
            );
            output.aliases = vec!["out".into()];
            b.options = vec![
                profile,
                conformance_option(
                    "retries",
                    None,
                    OptionShape::Scalar(SchemaType::u32()),
                    "Retry count",
                ),
                conformance_option(
                    "offset",
                    None,
                    OptionShape::Scalar(SchemaType::s64()),
                    "Start offset",
                ),
                color,
                output,
            ];
            b.flags = vec![
                conformance_flag("force", Some('f'), bool_shape(false, false), "Overwrite"),
                conformance_flag("cache", None, bool_shape(true, true), "Use the cache"),
                conformance_flag(
                    "verbose",
                    Some('v'),
                    FlagShape::CountFlag(Some(3)),
                    "More output",
                ),
            ];
            vec![conformance_node("deploy", "Deploy an artifact", Some(b))]
        }
        "vcs" => {
            let mut root = conformance_node("vcs", "Version control", None);
            let mut cwd = conformance_option(
                "cwd",
                None,
                OptionShape::Scalar(string()),
                "Working directory",
            );
            cwd.default = Some(SchemaValue::String("/".into()));
            root.globals.options.push(cwd);
            root.globals.flags.push(conformance_flag(
                "quiet",
                Some('q'),
                bool_shape(false, false),
                "Less output",
            ));
            root.subcommands = vec![CommandIndex(1), CommandIndex(2)];
            let mut commit_body = body();
            let mut message = conformance_option(
                "message",
                Some('m'),
                OptionShape::Scalar(string()),
                "Commit message",
            );
            message.required = true;
            commit_body.options.push(message);
            commit_body.flags.push(conformance_flag(
                "amend",
                None,
                bool_shape(false, false),
                "Amend the last commit",
            ));
            let mut commit = conformance_node("commit", "Record changes", Some(commit_body));
            commit.aliases = vec!["ci".into()];
            let mut status_body = body();
            status_body.flags.push(conformance_flag(
                "short",
                Some('s'),
                bool_shape(false, false),
                "Short format",
            ));
            let status =
                conformance_node("status", "Show the working tree state", Some(status_body));
            vec![root, commit, status]
        }
        "exec" => {
            b.positionals.tail = Some(conformance_tail(
                "command",
                None,
                true,
                "Command and its arguments",
            ));
            b.options.push(conformance_option(
                "cwd",
                None,
                OptionShape::Scalar(string()),
                "Working directory",
            ));
            b.flags.push(conformance_flag(
                "dry-run",
                Some('n'),
                bool_shape(false, false),
                "Print only",
            ));
            vec![conformance_node("exec", "Run a command", Some(b))]
        }
        "run" => {
            b.positionals.fixed =
                vec![conformance_positional("program", string(), true, "Program")];
            b.positionals.tail = Some(conformance_tail("args", Some(2), false, "Arguments"));
            vec![conformance_node("run", "Run a program", Some(b))]
        }
        "collect" => {
            let list = |repetition| {
                OptionShape::RepeatableList(RepeatableListShape {
                    repetition,
                    item_type: SchemaType::string(),
                })
            };
            let map = |repetition, duplicate_key_policy| {
                OptionShape::RepeatableMap(RepeatableMapShape {
                    repetition,
                    map_type: SchemaType::map(SchemaType::string(), SchemaType::string()),
                    duplicate_key_policy,
                })
            };
            b.options = vec![
                conformance_option(
                    "include",
                    Some('I'),
                    list(Repetition::Repeated),
                    "Include path",
                ),
                conformance_option("tag", None, list(Repetition::Delimited(',')), "Tag"),
                conformance_option(
                    "env",
                    Some('e'),
                    map(Repetition::Repeated, DuplicateKeyPolicy::Reject),
                    "Variable",
                ),
                conformance_option(
                    "label",
                    None,
                    map(Repetition::Either(','), DuplicateKeyPolicy::LastWins),
                    "Label",
                ),
            ];
            vec![conformance_node("collect", "Collect values", Some(b))]
        }
        "report" => {
            let mut mode = conformance_option(
                "mode",
                None,
                OptionShape::Scalar(SchemaType::r#enum(vec!["live".into(), "dry".into()])),
                "Mode",
            );
            mode.default = Some(SchemaValue::Enum { case: 0 });
            b.options = vec![
                conformance_option("user", None, OptionShape::Scalar(string()), "User"),
                conformance_option("password", None, OptionShape::Scalar(string()), "Password"),
                mode,
            ];
            b.flags = vec![
                conformance_flag("json", None, bool_shape(false, false), "JSON output"),
                conformance_flag("text", None, bool_shape(false, false), "Text output"),
            ];
            let present = |name: &str| Ref::Present(name.into());
            b.constraints = vec![
                Constraint::MutexGroups(vec![
                    RefGroup {
                        refs: vec![present("json")],
                    },
                    RefGroup {
                        refs: vec![present("text")],
                    },
                ]),
                Constraint::Implies(ImpliesC {
                    lhs_quant: Quantifier::All,
                    lhs: vec![present("user")],
                    rhs_quant: Quantifier::All,
                    rhs: vec![present("password")],
                }),
                Constraint::Forbids(ForbidsC {
                    lhs_quant: Quantifier::All,
                    lhs: vec![Ref::ValueIs(ValueIsRef {
                        name: "mode".into(),
                        value: SchemaValue::Enum { case: 1 },
                    })],
                    rhs: vec![present("json")],
                }),
            ];
            vec![conformance_node("report", "Write a report", Some(b))]
        }
        "env" => {
            let with_variable = |mut option: OptionSpec, variable: &str| {
                option.env_var = Some(variable.into());
                option
            };
            let mut token =
                conformance_option("token", None, OptionShape::Scalar(string()), "Token");
            token.required = true;
            let mut port =
                conformance_option("port", None, OptionShape::Scalar(SchemaType::u32()), "Port");
            port.default = Some(SchemaValue::U32(80));
            let path = conformance_option(
                "path",
                None,
                OptionShape::RepeatableList(RepeatableListShape {
                    repetition: Repetition::Delimited(':'),
                    item_type: string(),
                }),
                "Search path",
            );
            b.options = vec![
                with_variable(token, "TOKEN"),
                with_variable(port, "PORT"),
                with_variable(path, "PATHS"),
            ];
            let mut debug =
                conformance_flag("debug", None, bool_shape(false, false), "Debug output");
            debug.env_var = Some("DEBUG".into());
            let mut level =
                conformance_flag("level", None, FlagShape::CountFlag(Some(2)), "Log level");
            level.env_var = Some("LEVEL".into());
            b.flags = vec![debug, level];
            vec![conformance_node("env", "Read variables", Some(b))]
        }
        "numbers" => {
            b.positionals.fixed = vec![conformance_positional(
                "value",
                SchemaType::s32(),
                true,
                "Value",
            )];
            b.flags.push(conformance_flag(
                "one",
                Some('1'),
                bool_shape(false, false),
                "Use one",
            ));
            vec![conformance_node("numbers", "Read a number", Some(b))]
        }
        "bounded" => {
            b.positionals.fixed = vec![conformance_positional(
                "size",
                SchemaType::U8 {
                    restrictions: Some(NumericRestrictions {
                        min: Some(NumericBound::Unsigned(1)),
                        max: Some(NumericBound::Unsigned(10)),
                        unit: None,
                    }),
                    metadata: Default::default(),
                },
                true,
                "Size",
            )];
            b.options = vec![
                conformance_option(
                    "count",
                    None,
                    OptionShape::Scalar(SchemaType::u32()),
                    "Count",
                ),
                conformance_option(
                    "file",
                    None,
                    OptionShape::Scalar(SchemaType::path(PathSpec {
                        direction: PathDirection::InOut,
                        kind: PathKind::Any,
                        allowed_mime_types: None,
                        allowed_extensions: None,
                    })),
                    "File",
                ),
                conformance_option(
                    "site",
                    None,
                    OptionShape::Scalar(SchemaType::url(Default::default())),
                    "Site",
                ),
            ];
            vec![conformance_node("bounded", "Read a bounded size", Some(b))]
        }
        "payload" => {
            b.options = vec![
                conformance_option(
                    "data",
                    None,
                    OptionShape::Scalar(SchemaType::json()),
                    "Data",
                ),
                conformance_option(
                    "names",
                    None,
                    OptionShape::Scalar(SchemaType::list(string())),
                    "Names",
                ),
            ];
            vec![conformance_node("payload", "Read a payload", Some(b))]
        }
        other => panic!("unknown argv conformance fixture {other}"),
    };
    Tool {
        version: "1.0.0".into(),
        requires_filesystem: false,
        http_mount: None,
        schema: SchemaGraph::empty(),
        commands: CommandTree { nodes },
    }
}

#[test]
fn the_argv_conformance_corpus_matches_the_reference_parser() {
    let corpus: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../test-data/tool-argv-conformance/v1.json"
    ))
    .expect("valid argv conformance corpus");
    for case in corpus["cases"].as_array().expect("cases array") {
        let id = case["id"].as_str().expect("case id");
        let tool = conformance_tool(case["fixture"].as_str().expect("fixture"));
        let args: Vec<String> = case["args"]
            .as_array()
            .expect("args")
            .iter()
            .map(|arg| arg.as_str().expect("string argument").to_string())
            .collect();
        let variables: HashMap<String, String> = case["variables"]
            .as_object()
            .map(|variables| {
                variables
                    .iter()
                    .map(|(name, value)| (name.clone(), value.as_str().unwrap().to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let expected = &case["expected"];
        match parse_with_variables(&tool, &args, &variables) {
            Ok(ParsedToolArguments::Help(help)) => {
                assert_eq!(Some(help.as_str()), expected["help"].as_str(), "{id}")
            }
            Ok(ParsedToolArguments::Invoke {
                command_path,
                input,
            }) => {
                let graph = input.graph();
                let rendered =
                    crate::schema::render::to_json_value(graph, &graph.root, input.value())
                        .unwrap_or_else(|error| panic!("{id}: {error}"));
                assert_eq!(
                    serde_json::json!({ "path": command_path, "input": rendered }),
                    expected["invoke"],
                    "{id}"
                );
            }
            Err(error) => match expected["errorPrefix"].as_str() {
                Some(prefix) => assert!(error.starts_with(prefix), "{id}: {error}"),
                None => assert_eq!(Some(error.as_str()), expected["error"].as_str(), "{id}"),
            },
        }
    }
}
