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

use super::test_support::*;
use super::validation::{ToolValidationError, validate_tool};
use super::*;
use crate::schema::graph::{SchemaGraph, SchemaTypeDef};
use crate::schema::metadata::TypeId;
use crate::schema::schema_type::{
    DiscriminatorRule, NumericBound, NumericRestrictions, SchemaType, UnionBranch, UnionSpec,
    VariantCaseType,
};
use crate::schema::schema_value::SchemaValue;
use test_r::test;

#[test]
fn protobuf_round_trip_is_lossless() {
    let tool = kitchen_sink_tool();
    let protobuf: golem_schema::proto::golem::tool::Tool = tool.clone().into();
    let back = Tool::try_from(protobuf).expect("protobuf -> native should succeed");
    assert_eq!(tool, back);
}

#[test]
fn protobuf_rejects_formatter_without_required_doc() {
    let tool = kitchen_sink_tool();
    let mut protobuf: golem_schema::proto::golem::tool::Tool = tool.into();
    protobuf.commands.as_mut().unwrap().nodes[0]
        .body
        .as_mut()
        .unwrap()
        .result
        .as_mut()
        .unwrap()
        .formatters[0]
        .doc = None;

    assert!(Tool::try_from(protobuf).is_err());
}

#[test]
fn binary_round_trip_is_lossless() {
    let tool = kitchen_sink_tool();
    let bytes =
        crate::serialization::serialize(&tool).expect("binary serialization should succeed");
    let back: Tool =
        crate::serialization::deserialize(&bytes).expect("binary deserialization should succeed");
    assert_eq!(tool, back);
}

#[test]
fn openapi_json_round_trip_is_lossless() {
    use poem_openapi::types::{ParseFromJSON, ToJSON};

    let tool = kitchen_sink_tool();
    let json = tool.to_json();
    let back = Tool::parse_from_json(json).expect("OpenAPI JSON parsing should succeed");
    assert_eq!(tool, back);
}

// --- validation: happy path ---

#[test]
fn minimal_tool_is_valid() {
    let tool = tool_with_root(root("tool"));
    assert_eq!(validate_tool(&tool), Ok(()));
}

#[test]
fn rich_tool_without_input_variant_is_valid() {
    // A variant type is legal in an output (result) position; only inputs must
    // avoid it. Scalar inputs and a value-is literal that matches its type
    // exercise a rich-but-legal tool.
    let mut body = empty_body();
    body.options = vec![scalar_option("name", SchemaType::string())];
    body.flags = vec![bool_flag("verbose")];
    body.result = Some(ResultSpec {
        type_: SchemaType::variant(vec![variant_case("ok", None)]),
        doc: Doc::default(),
        formatters: vec![Formatter {
            name: "text".to_string(),
            doc: Doc::default(),
        }],
        default_formatter: "text".to_string(),
    });
    body.constraints = vec![Constraint::RequiresAll(vec![Ref::ValueIs(ValueIsRef {
        name: "name".to_string(),
        value: SchemaValue::String("x".to_string()),
    })])];

    let mut node = root("tool");
    node.body = Some(body);

    let tool = tool_with_root(node);
    assert_eq!(validate_tool(&tool), Ok(()));
}

#[test]
fn repeatable_map_value_is_uses_resolved_map_value_type() {
    let map_id = TypeId::new("config-map");
    let mut cfg = scalar_option("config", SchemaType::string());
    cfg.shape = OptionShape::RepeatableMap(RepeatableMapShape {
        repetition: Repetition::Repeated,
        map_type: SchemaType::ref_to(map_id.clone()),
        duplicate_key_policy: DuplicateKeyPolicy::Reject,
    });

    let mut body = empty_body();
    body.options = vec![cfg];
    body.constraints = vec![Constraint::RequiresAll(vec![Ref::ValueIs(ValueIsRef {
        name: "config".to_string(),
        value: SchemaValue::U32(1),
    })])];

    let mut node = root("tool");
    node.body = Some(body);
    let mut tool = tool_with_root(node);
    tool.schema.defs = vec![SchemaTypeDef {
        id: map_id,
        name: Some("ConfigMap".to_string()),
        body: SchemaType::map(SchemaType::string(), SchemaType::u32()),
    }];

    assert_eq!(validate_tool(&tool), Ok(()));
}

#[test]
fn value_is_one_item_literal_on_repeatable_list_option_is_accepted() {
    // A repeatable-list option collecting `list<u32>` items: a value-is matches
    // one occurrence (a `list<u32>`) exactly.
    let mut inc = scalar_option("inc", SchemaType::string());
    inc.shape = OptionShape::RepeatableList(RepeatableListShape {
        repetition: Repetition::Repeated,
        item_type: SchemaType::list(SchemaType::u32()),
    });
    let mut body = empty_body();
    body.options = vec![inc];
    body.constraints = vec![Constraint::RequiresAll(vec![Ref::ValueIs(ValueIsRef {
        name: "inc".to_string(),
        value: SchemaValue::List {
            elements: vec![SchemaValue::U32(1), SchemaValue::U32(2)],
        },
    })])];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);
    assert_eq!(validate_tool(&tool), Ok(()));
}

#[test]
fn value_is_into_nested_element_of_repeatable_list_option_is_rejected() {
    // A repeatable-list option collecting `list<u32>` items is a collecting
    // surface: its comparand is one occurrence (`list<u32>`), matched exactly. A
    // bare `u32` would be a nested element of one occurrence, which must NOT be
    // accepted (no element relaxation on a collecting surface).
    let mut inc = scalar_option("inc", SchemaType::string());
    inc.shape = OptionShape::RepeatableList(RepeatableListShape {
        repetition: Repetition::Repeated,
        item_type: SchemaType::list(SchemaType::u32()),
    });
    let mut body = empty_body();
    body.options = vec![inc];
    body.constraints = vec![Constraint::RequiresAll(vec![Ref::ValueIs(ValueIsRef {
        name: "inc".to_string(),
        value: SchemaValue::U32(1),
    })])];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);
    let errors = validate_tool(&tool).unwrap_err();
    assert!(
        errors.iter().any(|e| matches!(
            e,
            ToolValidationError::ValueIsTypeMismatch { name, .. } if name == "inc"
        )),
        "expected value-is mismatch for nested element of repeatable list, got {errors:?}"
    );
}

#[test]
fn value_is_whole_list_literal_on_tail_positional_is_rejected() {
    // A tail positional collects items into a list; its comparand is one item
    // (`string`), matched exactly. A whole-list literal must NOT be accepted.
    let mut body = empty_body();
    body.positionals.tail = Some(TailPositional {
        name: "args".to_string(),
        doc: Doc::default(),
        value_name: None,
        item_type: SchemaType::string(),
        min: 0,
        max: None,
        separator: None,
        verbatim: false,
        accepts_stdio: false,
    });
    body.constraints = vec![Constraint::RequiresAll(vec![Ref::ValueIs(ValueIsRef {
        name: "args".to_string(),
        value: SchemaValue::List {
            elements: vec![SchemaValue::String("prod".to_string())],
        },
    })])];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);
    let errors = validate_tool(&tool).unwrap_err();
    assert!(
        errors.iter().any(|e| matches!(
            e,
            ToolValidationError::ValueIsTypeMismatch { name, .. } if name == "args"
        )),
        "expected value-is mismatch for whole-list literal on tail, got {errors:?}"
    );
}

#[test]
fn value_is_into_map_value_of_scalar_option_is_accepted() {
    // A scalar option whose declared type is a map is a non-collecting value
    // surface: a value-is matches the whole map, or — under the one-level
    // relaxation — a single map value.
    let mut body = empty_body();
    body.options = vec![scalar_option(
        "cfg",
        SchemaType::map(SchemaType::string(), SchemaType::u32()),
    )];
    body.constraints = vec![Constraint::RequiresAll(vec![Ref::ValueIs(ValueIsRef {
        name: "cfg".to_string(),
        value: SchemaValue::U32(1),
    })])];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);
    assert_eq!(validate_tool(&tool), Ok(()));
}

// --- validation: failures ---

#[test]
fn empty_command_tree_is_rejected() {
    let tool = Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree { nodes: Vec::new() },
        schema: SchemaGraph::empty(),
    };
    let errors = validate_tool(&tool).unwrap_err();
    assert!(errors.contains(&ToolValidationError::EmptyCommandTree));
}

#[test]
fn invalid_identifier_is_rejected() {
    let tool = tool_with_root(root("Tool")); // uppercase is illegal
    let errors = validate_tool(&tool).unwrap_err();
    assert!(errors.iter().any(|e| matches!(
        e,
        ToolValidationError::InvalidIdentifier { value, .. } if value == "Tool"
    )));
}

#[test]
fn duplicate_subcommand_alias_is_rejected() {
    let mut parent = root("tool");
    parent.subcommands = vec![CommandIndex(1), CommandIndex(2)];
    let mut a = root("build");
    a.aliases = vec!["b".to_string()];
    let mut b = root("bundle");
    b.aliases = vec!["b".to_string()]; // collides with build's alias
    let tool = Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree {
            nodes: vec![parent, a, b],
        },
        schema: SchemaGraph::empty(),
    };
    let errors = validate_tool(&tool).unwrap_err();
    assert!(errors.iter().any(|e| matches!(
        e,
        ToolValidationError::DuplicateSubcommandName { name, .. } if name == "b"
    )));
}

#[test]
fn body_name_colliding_with_inherited_global_is_rejected() {
    let mut node = root("tool");
    node.globals = Globals {
        options: vec![scalar_option("shared", SchemaType::string())],
        flags: Vec::new(),
    };
    let mut body = empty_body();
    body.flags = vec![bool_flag("shared")]; // collides with the global option
    node.body = Some(body);

    let tool = tool_with_root(node);
    let errors = validate_tool(&tool).unwrap_err();
    assert!(errors.iter().any(|e| matches!(
        e,
        ToolValidationError::DuplicateName { name, .. } if name == "shared"
    )));
}

#[test]
fn unresolved_constraint_ref_is_rejected() {
    let mut body = empty_body();
    body.options = vec![scalar_option("name", SchemaType::string())];
    body.constraints = vec![Constraint::RequiresAll(vec![Ref::Present(
        "missing".to_string(),
    )])];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);
    let errors = validate_tool(&tool).unwrap_err();
    assert!(errors.iter().any(|e| matches!(
        e,
        ToolValidationError::UnresolvedConstraintRef { name, .. } if name == "missing"
    )));
}

#[test]
fn value_is_type_mismatch_is_rejected() {
    let mut body = empty_body();
    body.options = vec![scalar_option("count", SchemaType::s64())]; // declared int
    body.constraints = vec![Constraint::RequiresAll(vec![Ref::ValueIs(ValueIsRef {
        name: "count".to_string(),
        value: SchemaValue::String("not-an-int".to_string()),
    })])];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);
    let errors = validate_tool(&tool).unwrap_err();
    assert!(errors.iter().any(|e| matches!(
        e,
        ToolValidationError::ValueIsTypeMismatch { name, .. } if name == "count"
    )));
}

#[test]
fn value_is_into_list_element_is_accepted() {
    // option "tags" is list<string>; a bare string literal matches an element.
    let mut body = empty_body();
    body.options = vec![scalar_option(
        "tags",
        SchemaType::list(SchemaType::string()),
    )];
    body.constraints = vec![Constraint::RequiresAll(vec![Ref::ValueIs(ValueIsRef {
        name: "tags".to_string(),
        value: SchemaValue::String("x".to_string()),
    })])];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);
    assert_eq!(validate_tool(&tool), Ok(()));
}

#[test]
fn value_is_into_optional_list_element_is_accepted() {
    // option "tags" is option<list<string>>; a bare string literal matches an
    // element after peeling the option wrapper.
    let mut body = empty_body();
    body.options = vec![scalar_option(
        "tags",
        SchemaType::option(SchemaType::list(SchemaType::string())),
    )];
    body.constraints = vec![Constraint::RequiresAll(vec![Ref::ValueIs(ValueIsRef {
        name: "tags".to_string(),
        value: SchemaValue::String("x".to_string()),
    })])];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);
    assert_eq!(validate_tool(&tool), Ok(()));
}

#[test]
fn value_is_record_missing_field_is_rejected() {
    // option "rec" is record { a: string, b: string }; a record literal with
    // only one field does not validate against it.
    let mut body = empty_body();
    body.options = vec![scalar_option(
        "rec",
        SchemaType::record(vec![
            record_field("a", SchemaType::string()),
            record_field("b", SchemaType::string()),
        ]),
    )];
    body.constraints = vec![Constraint::RequiresAll(vec![Ref::ValueIs(ValueIsRef {
        name: "rec".to_string(),
        value: SchemaValue::Record {
            fields: vec![SchemaValue::String("x".to_string())],
        },
    })])];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);
    let errors = validate_tool(&tool).unwrap_err();
    assert!(errors.iter().any(|e| matches!(
        e,
        ToolValidationError::ValueIsTypeMismatch { name, .. } if name == "rec"
    )));
}

#[test]
fn unresolved_default_formatter_is_rejected() {
    let mut body = empty_body();
    body.result = Some(ResultSpec {
        type_: SchemaType::string(),
        doc: Doc::default(),
        formatters: vec![Formatter {
            name: "json".to_string(),
            doc: Doc::default(),
        }],
        default_formatter: "yaml".to_string(),
    });
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);
    let errors = validate_tool(&tool).unwrap_err();
    assert!(errors.iter().any(|e| matches!(
        e,
        ToolValidationError::UnresolvedDefaultFormatter { formatter, .. } if formatter == "yaml"
    )));
}

/// A tool `exit-probe` whose `fail` subcommand declares the error case `failed`
/// with the given exit code.
fn tool_with_error_exit_code(exit_code: u8) -> Tool {
    let mut parent = root("exit-probe");
    parent.subcommands = vec![CommandIndex(1)];
    let mut body = empty_body();
    body.errors = vec![ErrorCase {
        name: "failed".to_string(),
        doc: Doc::default(),
        kind: ErrorKind::RuntimeError,
        exit_code,
        payload: None,
    }];
    let mut fail = root("fail");
    fail.body = Some(body);
    Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree {
            nodes: vec![parent, fail],
        },
        schema: SchemaGraph::empty(),
    }
}

#[test]
fn error_case_with_exit_code_zero_is_rejected() {
    let errors = validate_tool(&tool_with_error_exit_code(0)).unwrap_err();
    assert_eq!(
        errors,
        vec![ToolValidationError::ZeroErrorExitCode {
            command: "fail".to_string(),
            error: "failed".to_string(),
        }]
    );
    assert_eq!(
        errors[0].to_string(),
        "error case \"failed\" in command \"fail\" has exit code 0, which means success; \
         a declared error needs an exit code from 1 to 255"
    );
}

#[test]
fn error_case_with_non_zero_exit_code_is_accepted() {
    for exit_code in [1, 124, 128, 255] {
        assert_eq!(
            validate_tool(&tool_with_error_exit_code(exit_code)),
            Ok(()),
            "exit code {exit_code}"
        );
    }
}

#[test]
fn verbatim_tail_without_separator_is_rejected() {
    let mut body = empty_body();
    body.positionals = Positionals {
        fixed: Vec::new(),
        tail: Some(TailPositional {
            name: "rest".to_string(),
            doc: Doc::default(),
            value_name: None,
            item_type: SchemaType::string(),
            min: 0,
            max: None,
            separator: None,
            verbatim: true,
            accepts_stdio: false,
        }),
    };
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);
    let errors = validate_tool(&tool).unwrap_err();
    assert!(errors.iter().any(|e| matches!(
        e,
        ToolValidationError::VerbatimWithoutSeparator { positional, .. } if positional == "rest"
    )));
}

#[test]
fn variant_in_input_position_is_rejected() {
    // A variant used directly as a positional input type.
    let mut body = empty_body();
    body.positionals = Positionals {
        fixed: vec![Positional {
            name: "arg".to_string(),
            doc: Doc::default(),
            value_name: None,
            type_: SchemaType::variant(vec![variant_case("ok", None)]),
            default: None,
            required: true,
            accepts_stdio: false,
        }],
        tail: None,
    };
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);
    let errors = validate_tool(&tool).unwrap_err();
    assert!(errors.iter().any(|e| matches!(
        e,
        ToolValidationError::VariantInInputPosition { position, .. } if position == "arg"
    )));
}

#[test]
fn variant_reachable_through_body_option_is_rejected() {
    let mut body = empty_body();
    body.options = vec![scalar_option(
        "out",
        SchemaType::variant(vec![variant_case("ok", None)]),
    )];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);
    let errors = validate_tool(&tool).unwrap_err();
    assert!(errors.iter().any(|e| matches!(
        e,
        ToolValidationError::VariantInInputPosition { position, .. } if position == "out"
    )));
}

#[test]
fn variant_reachable_through_global_option_is_rejected() {
    let mut node = root("tool");
    node.globals = Globals {
        options: vec![scalar_option(
            "opt",
            SchemaType::variant(vec![variant_case("ok", None)]),
        )],
        flags: Vec::new(),
    };
    let tool = tool_with_root(node);
    let errors = validate_tool(&tool).unwrap_err();
    assert!(errors.iter().any(|e| matches!(
        e,
        ToolValidationError::VariantInInputPosition { position, .. } if position == "opt"
    )));
}

#[test]
fn variant_reachable_through_named_ref_is_rejected() {
    // The input type is a named reference whose definition is (transitively) a
    // variant; ref resolution must still detect it.
    let mut schema = SchemaGraph::empty();
    schema.defs = vec![SchemaTypeDef {
        id: TypeId::new("payload"),
        name: None,
        body: SchemaType::record(vec![record_field(
            "inner",
            SchemaType::variant(vec![variant_case("ok", None)]),
        )]),
    }];
    let mut body = empty_body();
    body.options = vec![scalar_option(
        "out",
        SchemaType::ref_to(TypeId::new("payload")),
    )];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree { nodes: vec![node] },
        schema,
    };
    let errors = validate_tool(&tool).unwrap_err();
    assert!(errors.iter().any(|e| matches!(
        e,
        ToolValidationError::VariantInInputPosition { position, .. } if position == "out"
    )));
}

#[test]
fn scalar_default_type_mismatch_is_rejected() {
    let mut count = scalar_option("count", SchemaType::s64());
    count.default = Some(SchemaValue::String("nope".to_string()));
    let mut body = empty_body();
    body.options = vec![count];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);
    let errors = validate_tool(&tool).unwrap_err();
    assert!(errors.iter().any(|e| matches!(
        e,
        ToolValidationError::DefaultTypeMismatch { name, .. } if name == "count"
    )));
}

#[test]
fn positional_default_type_mismatch_is_rejected() {
    let mut body = empty_body();
    body.positionals = Positionals {
        fixed: vec![Positional {
            name: "n".to_string(),
            doc: Doc::default(),
            value_name: None,
            type_: SchemaType::s64(),
            default: Some(SchemaValue::String("nope".to_string())),
            required: false,
            accepts_stdio: false,
        }],
        tail: None,
    };
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);
    let errors = validate_tool(&tool).unwrap_err();
    assert!(errors.iter().any(|e| matches!(
        e,
        ToolValidationError::DefaultTypeMismatch { name, .. } if name == "n"
    )));
}

#[test]
fn repeatable_scalar_default_is_rejected() {
    // A repeatable option's default must be a list of element values, not a
    // bare element.
    let mut inc = scalar_option("inc", SchemaType::string());
    inc.shape = OptionShape::RepeatableList(RepeatableListShape {
        repetition: Repetition::Repeated,
        item_type: SchemaType::string(),
    });
    inc.default = Some(SchemaValue::String("x".to_string()));
    let mut body = empty_body();
    body.options = vec![inc];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);
    let errors = validate_tool(&tool).unwrap_err();
    assert!(errors.iter().any(|e| matches!(
        e,
        ToolValidationError::DefaultTypeMismatch { name, .. } if name == "inc"
    )));
}

#[test]
fn repeatable_list_default_is_accepted() {
    let mut inc = scalar_option("inc", SchemaType::string());
    inc.shape = OptionShape::RepeatableList(RepeatableListShape {
        repetition: Repetition::Repeated,
        item_type: SchemaType::string(),
    });
    inc.default = Some(SchemaValue::List {
        elements: vec![SchemaValue::String("x".to_string())],
    });
    let mut body = empty_body();
    body.options = vec![inc];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);
    assert_eq!(validate_tool(&tool), Ok(()));
}

#[test]
fn repeatable_map_default_must_be_a_map() {
    // A repeatable-map option's default must be the collected map value, not a
    // bare element.
    let mut cfg = scalar_option("config", SchemaType::string());
    cfg.shape = OptionShape::RepeatableMap(RepeatableMapShape {
        repetition: Repetition::Repeated,
        map_type: SchemaType::map(SchemaType::string(), SchemaType::string()),
        duplicate_key_policy: DuplicateKeyPolicy::Reject,
    });
    cfg.default = Some(SchemaValue::String("x".to_string()));
    let mut body = empty_body();
    body.options = vec![cfg];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);
    let errors = validate_tool(&tool).unwrap_err();
    assert!(errors.iter().any(|e| matches!(
        e,
        ToolValidationError::DefaultTypeMismatch { name, .. } if name == "config"
    )));
}

#[test]
fn repeatable_map_type_must_be_a_map() {
    // A repeatable-map option whose stored `map_type` is not a Map node is
    // rejected: the collected key-value value must be a map.
    let mut cfg = scalar_option("config", SchemaType::string());
    cfg.shape = OptionShape::RepeatableMap(RepeatableMapShape {
        repetition: Repetition::Repeated,
        map_type: SchemaType::string(),
        duplicate_key_policy: DuplicateKeyPolicy::Reject,
    });
    let mut body = empty_body();
    body.options = vec![cfg];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);
    let errors = validate_tool(&tool).unwrap_err();
    assert!(errors.iter().any(|e| matches!(
        e,
        ToolValidationError::RepeatableMapTypeNotMap { name, .. } if name == "config"
    )));
}

#[test]
fn dangling_ref_inside_non_map_repeatable_map_type_does_not_hide_not_map_error() {
    let mut cfg = scalar_option("config", SchemaType::string());
    cfg.shape = OptionShape::RepeatableMap(RepeatableMapShape {
        repetition: Repetition::Repeated,
        map_type: SchemaType::record(vec![record_field(
            "missing",
            SchemaType::ref_to(TypeId::new("missing")),
        )]),
        duplicate_key_policy: DuplicateKeyPolicy::Reject,
    });

    let mut body = empty_body();
    body.options = vec![cfg];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);

    let errors = validate_tool(&tool).unwrap_err();
    assert!(
        errors.iter().any(|e| matches!(
            e,
            ToolValidationError::UnresolvedTypeRef { command, position, id }
                if command == "tool" && position == "config" && id == "missing"
        )),
        "expected unresolved ref at config, got {errors:?}"
    );
    assert!(
        errors.iter().any(|e| matches!(
            e,
            ToolValidationError::RepeatableMapTypeNotMap { command, name }
                if command == "tool" && name == "config"
        )),
        "expected repeatable-map not-map error at config, got {errors:?}"
    );
}

#[test]
fn ill_formed_numeric_input_schema_is_rejected() {
    let mut body = empty_body();
    body.options = vec![scalar_option(
        "count",
        SchemaType::U32 {
            restrictions: Some(NumericRestrictions {
                min: Some(NumericBound::Unsigned(10)),
                max: Some(NumericBound::Unsigned(1)),
                unit: None,
            }),
            metadata: Default::default(),
        },
    )];

    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);

    let errors = validate_tool(&tool).unwrap_err();
    assert!(!errors.is_empty());
}

#[test]
fn global_repeatable_map_validates_map_key_refs() {
    let mut cfg = scalar_option("config", SchemaType::string());
    cfg.shape = OptionShape::RepeatableMap(RepeatableMapShape {
        repetition: Repetition::Repeated,
        map_type: SchemaType::map(
            SchemaType::ref_to(TypeId::new("missing-key")),
            SchemaType::string(),
        ),
        duplicate_key_policy: DuplicateKeyPolicy::Reject,
    });

    let mut node = root("tool");
    node.globals.options = vec![cfg];
    let tool = tool_with_root(node);

    let errors = validate_tool(&tool).unwrap_err();
    assert!(errors.iter().any(|e| matches!(
        e,
        ToolValidationError::UnresolvedTypeRef { id, .. } if id == "missing-key"
    )));
}

#[test]
fn repeatable_map_default_is_accepted() {
    let mut cfg = scalar_option("config", SchemaType::string());
    cfg.shape = OptionShape::RepeatableMap(RepeatableMapShape {
        repetition: Repetition::Repeated,
        map_type: SchemaType::map(SchemaType::string(), SchemaType::string()),
        duplicate_key_policy: DuplicateKeyPolicy::LastWins,
    });
    cfg.default = Some(SchemaValue::Map {
        entries: vec![(
            SchemaValue::String("a".to_string()),
            SchemaValue::String("1".to_string()),
        )],
    });
    let mut body = empty_body();
    body.options = vec![cfg];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);
    assert_eq!(validate_tool(&tool), Ok(()));
}

#[test]
fn dangling_type_ref_is_rejected() {
    // An option referencing a type id that has no definition in the graph.
    let mut body = empty_body();
    body.options = vec![scalar_option(
        "out",
        SchemaType::ref_to(TypeId::new("missing")),
    )];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node); // empty schema graph -> ref is dangling
    let errors = validate_tool(&tool).unwrap_err();
    assert!(errors.iter().any(|e| matches!(
        e,
        ToolValidationError::UnresolvedTypeRef { id, .. } if id == "missing"
    )));
}

#[test]
fn pure_recursive_alias_input_type_is_rejected() {
    let id = TypeId::new("cycle");
    let mut body = empty_body();
    body.options = vec![scalar_option("arg", SchemaType::ref_to(id.clone()))];
    let mut node = root("tool");
    node.body = Some(body);
    let mut tool = tool_with_root(node);
    tool.schema.defs = vec![SchemaTypeDef {
        id: id.clone(),
        name: Some("Cycle".to_string()),
        body: SchemaType::ref_to(id),
    }];

    assert!(
        validate_tool(&tool).is_err(),
        "a pure recursive alias never resolves to a concrete input type and must be rejected"
    );
}

#[test]
fn pure_recursive_alias_input_type_is_reported_once_at_input_position() {
    let id = TypeId::new("cycle");
    let mut body = empty_body();
    body.options = vec![scalar_option("arg", SchemaType::ref_to(id.clone()))];
    let mut node = root("tool");
    node.body = Some(body);
    let mut tool = tool_with_root(node);
    tool.schema.defs = vec![SchemaTypeDef {
        id: id.clone(),
        name: Some("Cycle".to_string()),
        body: SchemaType::ref_to(id),
    }];

    let errors = validate_tool(&tool).expect_err("recursive alias must be rejected");
    let recursive_alias_errors = errors
        .iter()
        .filter(|e| {
            matches!(
                e,
                ToolValidationError::IllFormedSchema { detail, .. }
                    if detail.contains("reference cycle with no concrete type")
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        recursive_alias_errors,
        vec![&ToolValidationError::IllFormedSchema {
            command: "tool".to_string(),
            position: "arg".to_string(),
            detail: "type reference `cycle` forms a reference cycle with no concrete type"
                .to_string(),
        }],
        "recursive alias should be reported once at the input that uses it, got {errors:?}"
    );
}

#[test]
fn value_is_on_pure_recursive_alias_is_not_suppressed_like_dangling_ref() {
    let id = TypeId::new("cycle");
    let mut body = empty_body();
    body.options = vec![scalar_option("arg", SchemaType::ref_to(id.clone()))];
    body.constraints = vec![Constraint::RequiresAll(vec![Ref::ValueIs(ValueIsRef {
        name: "arg".to_string(),
        value: SchemaValue::String("x".to_string()),
    })])];
    let mut node = root("tool");
    node.body = Some(body);
    let mut tool = tool_with_root(node);
    tool.schema.defs = vec![SchemaTypeDef {
        id: id.clone(),
        name: Some("Cycle".to_string()),
        body: SchemaType::ref_to(id),
    }];

    let errors = validate_tool(&tool).expect_err("recursive alias must be rejected");
    assert!(
        errors.iter().any(|e| matches!(
            e,
            ToolValidationError::IllFormedSchema { position, detail, .. }
                if position == "arg" && detail.contains("reference cycle with no concrete type")
        )),
        "expected the structural recursive-alias error, got {errors:?}"
    );
    // A reference cycle never resolves to a concrete type, so no literal can ever
    // satisfy it: unlike a *dangling* ref (which is suppressed in favor of the
    // separate `UnresolvedTypeRef`), the recursive comparand is a genuine
    // `value-is` mismatch and is reported alongside the structural error.
    assert!(
        errors.iter().any(|e| matches!(
            e,
            ToolValidationError::ValueIsTypeMismatch { name, .. } if name == "arg"
        )),
        "value-is mismatch on a recursive alias must not be suppressed, got {errors:?}"
    );
}

#[test]
fn mutual_recursive_alias_input_type_is_reported_once_at_input_position() {
    let a = TypeId::new("a");
    let b = TypeId::new("b");

    let mut body = empty_body();
    body.options = vec![scalar_option("arg", SchemaType::ref_to(a.clone()))];
    let mut node = root("tool");
    node.body = Some(body);
    let mut tool = tool_with_root(node);
    tool.schema.defs = vec![
        SchemaTypeDef {
            id: a.clone(),
            name: Some("A".to_string()),
            body: SchemaType::ref_to(b.clone()),
        },
        SchemaTypeDef {
            id: b,
            name: Some("B".to_string()),
            body: SchemaType::ref_to(a),
        },
    ];

    let errors = validate_tool(&tool).expect_err("recursive alias must be rejected");
    let recursive_alias_errors = errors
        .iter()
        .filter(|e| {
            matches!(
                e,
                ToolValidationError::IllFormedSchema { detail, .. }
                    if detail.contains("reference cycle with no concrete type")
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        recursive_alias_errors,
        vec![&ToolValidationError::IllFormedSchema {
            command: "tool".to_string(),
            position: "arg".to_string(),
            detail: "type reference `a` forms a reference cycle with no concrete type".to_string(),
        }],
        "mutual recursive alias should be reported once at the input that uses it, got {errors:?}"
    );
}

#[test]
fn dangling_type_ref_with_default_reports_only_unresolved_type_ref() {
    let mut opt = scalar_option("out", SchemaType::ref_to(TypeId::new("missing")));
    opt.default = Some(SchemaValue::String("x".to_string()));

    let mut body = empty_body();
    body.options = vec![opt];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);

    assert_eq!(
        validate_tool(&tool),
        Err(vec![ToolValidationError::UnresolvedTypeRef {
            command: "tool".to_string(),
            position: "out".to_string(),
            id: "missing".to_string(),
        }])
    );
}

#[test]
fn dangling_type_ref_does_not_hide_independent_default_type_mismatch() {
    let mut opt = scalar_option(
        "arg",
        SchemaType::record(vec![record_field(
            "missing",
            SchemaType::ref_to(TypeId::new("missing")),
        )]),
    );
    opt.default = Some(SchemaValue::String("not-a-record".to_string()));

    let mut body = empty_body();
    body.options = vec![opt];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);

    let errors = validate_tool(&tool).unwrap_err();
    assert!(
        errors.iter().any(|e| matches!(
            e,
            ToolValidationError::UnresolvedTypeRef { command, position, id }
                if command == "tool" && position == "arg" && id == "missing"
        )),
        "expected unresolved ref at arg, got {errors:?}"
    );
    assert!(
        errors.iter().any(|e| matches!(
            e,
            ToolValidationError::DefaultTypeMismatch { command, name }
                if command == "tool" && name == "arg"
        )),
        "expected independent default mismatch at arg, got {errors:?}"
    );
}

#[test]
fn dangling_type_ref_with_value_is_reports_only_unresolved_type_ref() {
    let mut body = empty_body();
    body.options = vec![scalar_option(
        "out",
        SchemaType::ref_to(TypeId::new("missing")),
    )];
    body.constraints = vec![Constraint::RequiresAll(vec![Ref::ValueIs(ValueIsRef {
        name: "out".to_string(),
        value: SchemaValue::String("x".to_string()),
    })])];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);

    assert_eq!(
        validate_tool(&tool),
        Err(vec![ToolValidationError::UnresolvedTypeRef {
            command: "tool".to_string(),
            position: "out".to_string(),
            id: "missing".to_string(),
        }])
    );
}

#[test]
fn dangling_ref_while_peeling_value_is_option_list_reports_only_unresolved_type_ref() {
    let mut body = empty_body();
    body.options = vec![scalar_option(
        "out",
        SchemaType::option(SchemaType::ref_to(TypeId::new("missing-list"))),
    )];
    body.constraints = vec![Constraint::RequiresAll(vec![Ref::ValueIs(ValueIsRef {
        name: "out".to_string(),
        value: SchemaValue::String("x".to_string()),
    })])];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);

    assert_eq!(
        validate_tool(&tool),
        Err(vec![ToolValidationError::UnresolvedTypeRef {
            command: "tool".to_string(),
            position: "out".to_string(),
            id: "missing-list".to_string(),
        }])
    );
}

#[test]
fn recursive_ref_while_peeling_value_is_option_is_not_suppressed_as_dangling() {
    let cycle_id = TypeId::new("cycle");
    let mut body = empty_body();
    body.options = vec![scalar_option(
        "out",
        SchemaType::option(SchemaType::ref_to(cycle_id.clone())),
    )];
    body.constraints = vec![Constraint::RequiresAll(vec![Ref::ValueIs(ValueIsRef {
        name: "out".to_string(),
        value: SchemaValue::String("x".to_string()),
    })])];
    let mut node = root("tool");
    node.body = Some(body);
    let mut tool = tool_with_root(node);
    tool.schema.defs = vec![SchemaTypeDef {
        id: cycle_id.clone(),
        name: Some("Cycle".to_string()),
        body: SchemaType::ref_to(cycle_id),
    }];

    let errors = validate_tool(&tool).expect_err("recursive alias must not suppress value-is");
    assert!(
        errors.iter().any(|e| matches!(
            e,
            ToolValidationError::ValueIsTypeMismatch { command, name }
                if command == "tool" && name == "out"
        )),
        "expected value-is mismatch for recursive option alias, got {errors:?}"
    );
}

#[test]
fn dangling_type_ref_does_not_hide_independent_value_is_type_mismatch() {
    let mut body = empty_body();
    body.options = vec![scalar_option(
        "arg",
        SchemaType::record(vec![record_field(
            "missing",
            SchemaType::ref_to(TypeId::new("missing")),
        )]),
    )];
    body.constraints = vec![Constraint::RequiresAll(vec![Ref::ValueIs(ValueIsRef {
        name: "arg".to_string(),
        value: SchemaValue::String("not-a-record".to_string()),
    })])];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);

    let errors = validate_tool(&tool).unwrap_err();
    assert!(
        errors.iter().any(|e| matches!(
            e,
            ToolValidationError::UnresolvedTypeRef { command, position, id }
                if command == "tool" && position == "arg" && id == "missing"
        )),
        "expected unresolved ref at arg, got {errors:?}"
    );
    assert!(
        errors.iter().any(|e| matches!(
            e,
            ToolValidationError::ValueIsTypeMismatch { command, name }
                if command == "tool" && name == "arg"
        )),
        "expected independent value-is mismatch at arg, got {errors:?}"
    );
}

#[test]
fn dangling_type_ref_does_not_hide_independent_inline_schema_error() {
    let mut body = empty_body();
    body.options = vec![scalar_option(
        "arg",
        SchemaType::record(vec![
            record_field("missing", SchemaType::ref_to(TypeId::new("missing"))),
            record_field(
                "bad",
                SchemaType::U32 {
                    restrictions: Some(NumericRestrictions {
                        min: Some(NumericBound::Unsigned(10)),
                        max: Some(NumericBound::Unsigned(1)),
                        unit: None,
                    }),
                    metadata: Default::default(),
                },
            ),
        ]),
    )];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);

    let errors = validate_tool(&tool).unwrap_err();
    assert!(
        errors.iter().any(|e| matches!(
            e,
            ToolValidationError::UnresolvedTypeRef { command, position, id }
                if command == "tool" && position == "arg" && id == "missing"
        )),
        "expected unresolved ref at arg, got {errors:?}"
    );
    assert!(
        errors.iter().any(|e| matches!(
            e,
            ToolValidationError::IllFormedSchema { command, position, detail }
                if command == "tool"
                    && position == "arg"
                    && detail.contains("numeric min bound is greater than max bound")
        )),
        "expected independent invalid numeric restriction at arg, got {errors:?}"
    );
}

#[test]
fn dangling_type_ref_does_not_hide_independent_map_key_schema_error() {
    let mut body = empty_body();
    body.options = vec![scalar_option(
        "arg",
        SchemaType::record(vec![
            record_field("missing", SchemaType::ref_to(TypeId::new("missing"))),
            record_field(
                "bad-map",
                SchemaType::map(
                    SchemaType::record(vec![record_field("key", SchemaType::string())]),
                    SchemaType::string(),
                ),
            ),
        ]),
    )];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);

    let errors = validate_tool(&tool).unwrap_err();
    assert!(
        errors.iter().any(|e| matches!(
            e,
            ToolValidationError::UnresolvedTypeRef { command, position, id }
                if command == "tool" && position == "arg" && id == "missing"
        )),
        "expected unresolved ref at arg, got {errors:?}"
    );
    assert!(
        errors.iter().any(|e| matches!(
            e,
            ToolValidationError::IllFormedSchema { command, position, detail }
                if command == "tool"
                    && position == "arg"
                    && detail.contains("map key must be a primitive type")
        )),
        "expected independent non-primitive map key error at arg, got {errors:?}"
    );
}

#[test]
fn dangling_union_branch_body_reports_only_unresolved_type_ref() {
    let mut body = empty_body();
    body.options = vec![scalar_option(
        "arg",
        SchemaType::union(UnionSpec {
            branches: vec![UnionBranch {
                tag: "text".to_string(),
                body: SchemaType::ref_to(TypeId::new("missing")),
                discriminator: DiscriminatorRule::Prefix {
                    prefix: "x".to_string(),
                },
                metadata: Default::default(),
            }],
        }),
    )];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);

    assert_eq!(
        validate_tool(&tool),
        Err(vec![ToolValidationError::UnresolvedTypeRef {
            command: "tool".to_string(),
            position: "arg".to_string(),
            id: "missing".to_string(),
        }])
    );
}

#[test]
fn dangling_ref_in_definition_does_not_hide_independent_definition_schema_error() {
    let mut schema = SchemaGraph::empty();
    schema.defs = vec![SchemaTypeDef {
        id: TypeId::new("outer"),
        name: None,
        body: SchemaType::record(vec![
            record_field("missing", SchemaType::ref_to(TypeId::new("missing"))),
            record_field(
                "bad",
                SchemaType::U32 {
                    restrictions: Some(NumericRestrictions {
                        min: Some(NumericBound::Unsigned(10)),
                        max: Some(NumericBound::Unsigned(1)),
                        unit: None,
                    }),
                    metadata: Default::default(),
                },
            ),
        ]),
    }];
    let tool = Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree {
            nodes: vec![root("tool")],
        },
        schema,
    };

    let errors = validate_tool(&tool).unwrap_err();
    assert!(
        errors.iter().any(|e| matches!(
            e,
            ToolValidationError::UnresolvedTypeRef { command, position, id }
                if command == "<def outer>" && position == "outer" && id == "missing"
        )),
        "expected unresolved ref in def outer, got {errors:?}"
    );
    assert!(
        errors.iter().any(|e| matches!(
            e,
            ToolValidationError::IllFormedSchema { command, position, detail }
                if command == "<def outer>"
                    && position == "outer"
                    && detail.contains("numeric min bound is greater than max bound")
        )),
        "expected independent invalid numeric restriction in def outer, got {errors:?}"
    );
}

#[test]
fn dangling_repeatable_map_type_reports_only_unresolved_type_ref() {
    let mut cfg = scalar_option("config", SchemaType::string());
    cfg.shape = OptionShape::RepeatableMap(RepeatableMapShape {
        repetition: Repetition::Repeated,
        map_type: SchemaType::ref_to(TypeId::new("missing-map")),
        duplicate_key_policy: DuplicateKeyPolicy::Reject,
    });

    let mut body = empty_body();
    body.options = vec![cfg];
    let mut node = root("tool");
    node.body = Some(body);
    let tool = tool_with_root(node);

    assert_eq!(
        validate_tool(&tool),
        Err(vec![ToolValidationError::UnresolvedTypeRef {
            command: "tool".to_string(),
            position: "config".to_string(),
            id: "missing-map".to_string(),
        }])
    );
}

#[test]
fn repeatable_map_recursive_alias_type_is_rejected() {
    let map_id = TypeId::new("config-map");
    let mut cfg = scalar_option("config", SchemaType::string());
    cfg.shape = OptionShape::RepeatableMap(RepeatableMapShape {
        repetition: Repetition::Repeated,
        map_type: SchemaType::ref_to(map_id.clone()),
        duplicate_key_policy: DuplicateKeyPolicy::Reject,
    });

    let mut body = empty_body();
    body.options = vec![cfg];
    let mut node = root("tool");
    node.body = Some(body);
    let mut tool = tool_with_root(node);
    tool.schema.defs = vec![SchemaTypeDef {
        id: map_id.clone(),
        name: Some("ConfigMap".to_string()),
        body: SchemaType::ref_to(map_id),
    }];

    let errors = validate_tool(&tool).expect_err("recursive alias is not a map type");
    assert!(
        errors.iter().any(|e| matches!(
            e,
            ToolValidationError::RepeatableMapTypeNotMap { command, name }
                if command == "tool" && name == "config"
        )),
        "expected repeatable-map not-map error for recursive alias, got {errors:?}"
    );
}

#[test]
fn duplicate_type_ids_in_tool_schema_are_rejected() {
    let mut schema = SchemaGraph::empty();
    schema.defs = vec![
        SchemaTypeDef {
            id: TypeId::new("dup"),
            name: Some("First".to_string()),
            body: SchemaType::string(),
        },
        SchemaTypeDef {
            id: TypeId::new("dup"),
            name: Some("Second".to_string()),
            body: SchemaType::u32(),
        },
    ];

    let tool = Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree {
            nodes: vec![root("tool")],
        },
        schema,
    };

    assert!(
        validate_tool(&tool).is_err(),
        "tool validation must reject duplicate schema definition ids before wire encoding fails"
    );
}

#[test]
fn dangling_ref_in_definition_is_rejected() {
    // A definition body references a type id that is not in the graph; this is
    // caught even though no command position references the definition.
    let mut schema = SchemaGraph::empty();
    schema.defs = vec![SchemaTypeDef {
        id: TypeId::new("outer"),
        name: None,
        body: SchemaType::list(SchemaType::ref_to(TypeId::new("inner-missing"))),
    }];
    let tool = Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree {
            nodes: vec![root("tool")],
        },
        schema,
    };
    let errors = validate_tool(&tool).unwrap_err();
    assert!(errors.iter().any(|e| matches!(
        e,
        ToolValidationError::UnresolvedTypeRef { id, .. } if id == "inner-missing"
    )));
}

#[test]
fn constructor_def_nested_alias_dangling_ref_is_reported_once_at_constructor_def() {
    let outer = TypeId::new("outer");
    let alias = TypeId::new("alias");
    let missing = TypeId::new("missing");

    let mut body = empty_body();
    body.options = vec![scalar_option("arg", SchemaType::ref_to(outer.clone()))];
    let mut node = root("tool");
    node.body = Some(body);

    let mut schema = SchemaGraph::empty();
    schema.defs = vec![
        SchemaTypeDef {
            id: outer.clone(),
            name: None,
            body: SchemaType::record(vec![record_field(
                "field",
                SchemaType::ref_to(alias.clone()),
            )]),
        },
        SchemaTypeDef {
            id: alias,
            name: None,
            body: SchemaType::ref_to(missing),
        },
    ];

    let tool = Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree { nodes: vec![node] },
        schema,
    };

    let errors = validate_tool(&tool).unwrap_err();
    assert_eq!(
        errors
            .iter()
            .filter(|e| matches!(e, ToolValidationError::UnresolvedTypeRef { id, .. } if id == "missing"))
            .collect::<Vec<_>>(),
        vec![&ToolValidationError::UnresolvedTypeRef {
            command: "<def outer>".to_string(),
            position: "outer".to_string(),
            id: "missing".to_string(),
        }],
        "nested alias failure should be reported once at the constructor def, got {errors:?}"
    );
}

#[test]
fn repeated_alias_dangling_ref_in_one_constructor_def_is_reported_once() {
    let outer = TypeId::new("outer");
    let alias = TypeId::new("alias");
    let missing = TypeId::new("missing");

    let mut schema = SchemaGraph::empty();
    schema.defs = vec![
        SchemaTypeDef {
            id: outer.clone(),
            name: None,
            body: SchemaType::record(vec![
                record_field("first", SchemaType::ref_to(alias.clone())),
                record_field("second", SchemaType::ref_to(alias.clone())),
            ]),
        },
        SchemaTypeDef {
            id: alias,
            name: None,
            body: SchemaType::ref_to(missing),
        },
    ];

    let tool = Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree {
            nodes: vec![root("tool")],
        },
        schema,
    };

    let errors = validate_tool(&tool).unwrap_err();
    let unresolved = errors
        .iter()
        .filter(
            |e| matches!(e, ToolValidationError::UnresolvedTypeRef { id, .. } if id == "missing"),
        )
        .collect::<Vec<_>>();
    assert_eq!(
        unresolved,
        vec![&ToolValidationError::UnresolvedTypeRef {
            command: "<def outer>".to_string(),
            position: "outer".to_string(),
            id: "missing".to_string(),
        }],
        "the same alias-chain failure should be reported once at the outer constructor def, got {errors:?}"
    );
}

#[test]
fn covered_alias_id_does_not_skip_later_duplicate_def_body_validation() {
    let dup = TypeId::new("dup");
    let ok = TypeId::new("ok");
    let missing = TypeId::new("missing");

    let mut body = empty_body();
    body.options = vec![scalar_option("arg", SchemaType::ref_to(dup.clone()))];
    let mut node = root("tool");
    node.body = Some(body);

    let mut schema = SchemaGraph::empty();
    schema.defs = vec![
        SchemaTypeDef {
            id: dup.clone(),
            name: Some("FirstDup".to_string()),
            body: SchemaType::ref_to(ok.clone()),
        },
        SchemaTypeDef {
            id: ok,
            name: Some("Ok".to_string()),
            body: SchemaType::string(),
        },
        SchemaTypeDef {
            id: dup,
            name: Some("SecondDup".to_string()),
            body: SchemaType::record(vec![record_field("bad", SchemaType::ref_to(missing))]),
        },
    ];

    let tool = Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree { nodes: vec![node] },
        schema,
    };

    let errors = validate_tool(&tool).unwrap_err();
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ToolValidationError::DuplicateTypeId { id } if id == "dup")),
        "expected duplicate type id to be reported, got {errors:?}"
    );
    assert!(
        errors.iter().any(|e| matches!(
            e,
            ToolValidationError::UnresolvedTypeRef { command, position, id }
                if command == "<def dup>" && position == "dup" && id == "missing"
        )),
        "covered alias id should not suppress validation of a later duplicate definition body, got {errors:?}"
    );
}

#[test]
fn covered_alias_id_does_not_skip_later_duplicate_pure_alias_body_validation() {
    let dup = TypeId::new("dup");
    let ok = TypeId::new("ok");
    let missing = TypeId::new("missing");

    let mut body = empty_body();
    body.options = vec![scalar_option("arg", SchemaType::ref_to(dup.clone()))];
    let mut node = root("tool");
    node.body = Some(body);

    let mut schema = SchemaGraph::empty();
    schema.defs = vec![
        SchemaTypeDef {
            id: dup.clone(),
            name: Some("FirstDup".to_string()),
            body: SchemaType::ref_to(ok.clone()),
        },
        SchemaTypeDef {
            id: ok,
            name: Some("Ok".to_string()),
            body: SchemaType::string(),
        },
        SchemaTypeDef {
            id: dup,
            name: Some("SecondDup".to_string()),
            body: SchemaType::ref_to(missing),
        },
    ];

    let tool = Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree { nodes: vec![node] },
        schema,
    };

    let errors = validate_tool(&tool).unwrap_err();
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ToolValidationError::DuplicateTypeId { id } if id == "dup")),
        "expected duplicate type id to be reported, got {errors:?}"
    );
    assert!(
        errors.iter().any(|e| matches!(
            e,
            ToolValidationError::UnresolvedTypeRef { command, position, id }
                if command == "<def dup>" && position == "dup" && id == "missing"
        )),
        "covered alias id should not suppress validation of a later duplicate pure-alias definition body, got {errors:?}"
    );
}

#[test]
fn unused_dangling_def_is_not_suppressed_by_same_missing_ref_at_input_position() {
    let missing = TypeId::new("missing");

    let mut body = empty_body();
    body.options = vec![scalar_option("out", SchemaType::ref_to(missing.clone()))];
    let mut node = root("tool");
    node.body = Some(body);

    let mut schema = SchemaGraph::empty();
    schema.defs = vec![SchemaTypeDef {
        id: TypeId::new("unused"),
        name: None,
        body: SchemaType::list(SchemaType::ref_to(missing.clone())),
    }];

    let tool = Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree { nodes: vec![node] },
        schema,
    };

    let errors = validate_tool(&tool).unwrap_err();
    assert!(
        errors.iter().any(|e| matches!(
            e,
            ToolValidationError::UnresolvedTypeRef { command, position, id }
                if command == "tool" && position == "out" && id == "missing"
        )),
        "expected unresolved ref at input position, got {errors:?}"
    );
    assert!(
        errors.iter().any(|e| matches!(
            e,
            ToolValidationError::UnresolvedTypeRef { command, position, id }
                if command == "<def unused>" && position == "unused" && id == "missing"
        )),
        "expected same missing ref in unused definition to still be reported, got {errors:?}"
    );
}

#[test]
fn out_of_bounds_command_index_is_rejected() {
    let mut node = root("tool");
    node.subcommands = vec![CommandIndex(9)];
    let tool = tool_with_root(node);
    let errors = validate_tool(&tool).unwrap_err();
    assert!(errors.iter().any(|e| matches!(
        e,
        ToolValidationError::CommandIndexOutOfBounds { index: 9, .. }
    )));
}

#[test]
fn duplicate_global_short_across_levels_is_rejected() {
    let mut alpha = scalar_option("alpha", SchemaType::string());
    alpha.short = Some('a');
    let mut apex = scalar_option("apex", SchemaType::string());
    apex.short = Some('a');

    let mut parent = root("tool");
    parent.globals = Globals {
        options: vec![alpha],
        flags: Vec::new(),
    };
    parent.subcommands = vec![CommandIndex(1)];
    let mut child = root("sub");
    child.globals = Globals {
        options: vec![apex],
        flags: Vec::new(),
    };

    let tool = Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree {
            nodes: vec![parent, child],
        },
        schema: SchemaGraph::empty(),
    };
    let errors = validate_tool(&tool).unwrap_err();
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ToolValidationError::DuplicateShort { short: 'a', .. }))
    );
}

#[test]
fn orphan_command_node_is_rejected() {
    let parent = root("tool"); // no subcommands -> node 1 is unreachable
    let orphan = root("orphan");
    let tool = Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree {
            nodes: vec![parent, orphan],
        },
        schema: SchemaGraph::empty(),
    };
    let errors = validate_tool(&tool).unwrap_err();
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ToolValidationError::UnreachableCommandNode { index: 1 }))
    );
}

#[test]
fn command_tree_cycle_is_rejected() {
    // 0 -> 1 -> 0 forms a cycle.
    let mut a = root("tool");
    a.subcommands = vec![CommandIndex(1)];
    let mut b = root("sub");
    b.subcommands = vec![CommandIndex(0)];
    let tool = Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree { nodes: vec![a, b] },
        schema: SchemaGraph::empty(),
    };
    let errors = validate_tool(&tool).unwrap_err();
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ToolValidationError::CommandTreeCycle { .. }))
    );
}

#[test]
fn shared_subcommand_is_rejected() {
    // 0 -> {1, 2}; both 1 and 2 reference 3, giving node 3 two parents.
    let mut r = root("tool");
    r.subcommands = vec![CommandIndex(1), CommandIndex(2)];
    let mut a = root("alpha");
    a.subcommands = vec![CommandIndex(3)];
    let mut b = root("beta");
    b.subcommands = vec![CommandIndex(3)];
    let c = root("gamma");
    let tool = Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree {
            nodes: vec![r, a, b, c],
        },
        schema: SchemaGraph::empty(),
    };
    let errors = validate_tool(&tool).unwrap_err();
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ToolValidationError::DuplicateCommandParent { index: 3 }))
    );
}

#[test]
fn identifier_grammar() {
    assert!(validation::is_valid_identifier("build"));
    assert!(validation::is_valid_identifier("build-all"));
    assert!(validation::is_valid_identifier("x1"));
    assert!(!validation::is_valid_identifier("Build"));
    assert!(!validation::is_valid_identifier("1build"));
    assert!(!validation::is_valid_identifier("build-"));
    assert!(!validation::is_valid_identifier("build--all"));
    assert!(!validation::is_valid_identifier(""));
    assert!(!validation::is_valid_identifier("snake_case"));
}

fn variant_case(name: &str, payload: Option<SchemaType>) -> VariantCaseType {
    VariantCaseType {
        name: name.to_string(),
        payload,
        metadata: Default::default(),
    }
}
