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

use super::*;
use crate::schema::graph::{SchemaGraph, SchemaTypeDef};
use crate::schema::metadata::TypeId;
use crate::schema::schema_type::{NamedFieldType, SchemaType};
use crate::schema::schema_value::SchemaValue;
// --- builders ---

/// Root command node with no body and no subcommands.
pub fn root(name: &str) -> CommandNode {
    CommandNode {
        name: name.to_string(),
        aliases: Vec::new(),
        doc: Doc::default(),
        http: None,
        globals: Globals::default(),
        subcommands: Vec::new(),
        body: None,
    }
}

pub fn empty_body() -> CommandBody {
    CommandBody {
        prompt_hint: None,
        resource_read: None,
        positionals: Positionals::default(),
        options: Vec::new(),
        flags: Vec::new(),
        constraints: Vec::new(),
        stdin: None,
        stdout: None,
        stderr: None,
        result: None,
        errors: Vec::new(),
        annotations: None,
    }
}

/// A required scalar option carrying the given value type.
pub(super) fn scalar_option(long: &str, ty: SchemaType) -> OptionSpec {
    OptionSpec {
        long: long.to_string(),
        short: None,
        aliases: Vec::new(),
        doc: Doc::default(),
        value_name: None,
        shape: OptionShape::Scalar(ty),
        default: None,
        required: false,
        env_var: None,
    }
}

pub(super) fn bool_flag(long: &str) -> FlagSpec {
    FlagSpec {
        long: long.to_string(),
        short: None,
        aliases: Vec::new(),
        doc: Doc::default(),
        shape: FlagShape::BoolFlag(BoolFlagShape {
            default: false,
            negatable: false,
        }),
        env_var: None,
    }
}

pub(super) fn record_field(name: &str, body: SchemaType) -> NamedFieldType {
    NamedFieldType {
        name: name.to_string(),
        body,
        metadata: Default::default(),
    }
}

/// A single-command tool with one root command and an empty schema graph.
pub fn tool_with_root(node: CommandNode) -> Tool {
    Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree { nodes: vec![node] },
        schema: SchemaGraph::empty(),
    }
}

// --- round-trip ---

/// A tool exercising the command-body constructs plus a named schema-graph
/// definition referenced from an input position, used to confirm the native
/// <-> wire conversion is lossless. It is not required to satisfy the
/// producer-side invariants.
pub fn kitchen_sink_tool() -> Tool {
    let mut schema = SchemaGraph::empty();
    schema.defs = vec![SchemaTypeDef {
        id: TypeId::new("color"),
        name: Some("Color".to_string()),
        body: SchemaType::r#enum(vec!["red".to_string(), "green".to_string()]),
    }];
    let color_ref = SchemaType::ref_to(TypeId::new("color"));

    let mut body = empty_body();
    body.positionals = Positionals {
        fixed: vec![Positional {
            name: "input".to_string(),
            doc: Doc::default(),
            value_name: Some("INPUT".to_string()),
            type_: color_ref.clone(),
            default: Some(SchemaValue::Enum { case: 0 }),
            required: true,
            accepts_stdio: false,
        }],
        tail: Some(TailPositional {
            name: "rest".to_string(),
            doc: Doc::default(),
            value_name: None,
            item_type: SchemaType::string(),
            min: 0,
            max: Some(3),
            separator: Some("--".to_string()),
            verbatim: true,
            accepts_stdio: true,
        }),
    };
    body.options = vec![
        OptionSpec {
            long: "level".to_string(),
            short: Some('l'),
            aliases: vec!["lvl".to_string()],
            doc: Doc::default(),
            value_name: None,
            shape: OptionShape::OptionalScalar(SchemaType::s64()),
            default: Some(SchemaValue::S64(2)),
            required: false,
            env_var: Some("LEVEL".to_string()),
        },
        OptionSpec {
            long: "inc".to_string(),
            short: None,
            aliases: Vec::new(),
            doc: Doc::default(),
            value_name: None,
            shape: OptionShape::RepeatableList(RepeatableListShape {
                repetition: Repetition::Either(','),
                item_type: SchemaType::string(),
            }),
            default: None,
            required: false,
            env_var: None,
        },
        OptionSpec {
            long: "config".to_string(),
            short: Some('c'),
            aliases: Vec::new(),
            doc: Doc::default(),
            value_name: Some("KEY=VALUE".to_string()),
            shape: OptionShape::RepeatableMap(RepeatableMapShape {
                repetition: Repetition::Repeated,
                map_type: SchemaType::map(SchemaType::string(), SchemaType::string()),
                duplicate_key_policy: DuplicateKeyPolicy::LastWins,
            }),
            default: None,
            required: false,
            env_var: None,
        },
    ];
    body.flags = vec![
        bool_flag("verbose"),
        FlagSpec {
            long: "count".to_string(),
            short: Some('c'),
            aliases: Vec::new(),
            doc: Doc::default(),
            shape: FlagShape::CountFlag(Some(3)),
            env_var: None,
        },
    ];
    body.constraints = vec![
        Constraint::RequiresAll(vec![Ref::Present("level".to_string())]),
        Constraint::MutexGroups(vec![RefGroup {
            refs: vec![Ref::ValueIs(ValueIsRef {
                name: "level".to_string(),
                value: SchemaValue::S64(5),
            })],
        }]),
        Constraint::Implies(ImpliesC {
            lhs_quant: Quantifier::All,
            lhs: vec![Ref::Present("verbose".to_string())],
            rhs_quant: Quantifier::Any,
            rhs: vec![Ref::Present("level".to_string())],
        }),
        Constraint::Forbids(ForbidsC {
            lhs_quant: Quantifier::Any,
            lhs: vec![Ref::Present("count".to_string())],
            rhs: vec![Ref::Present("verbose".to_string())],
        }),
    ];
    body.result = Some(ResultSpec {
        type_: SchemaType::record(vec![record_field("field", SchemaType::string())]),
        doc: Doc::default(),
        formatters: vec![Formatter {
            name: "json".to_string(),
            doc: Doc::default(),
        }],
        default_formatter: "json".to_string(),
    });
    body.errors = vec![ErrorCase {
        name: "boom".to_string(),
        doc: Doc {
            summary: "boom".to_string(),
            description: "kaboom".to_string(),
            examples: vec![Example {
                title: "t".to_string(),
                body: "b".to_string(),
            }],
        },
        kind: ErrorKind::RuntimeError,
        exit_code: 2,
        payload: Some(SchemaType::string()),
    }];
    body.annotations = Some(CommandAnnotations {
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
        cache_ttl_nanos: None,
    });
    body.stdin = Some(StreamSpec {
        doc: Doc::default(),
        mime: vec!["text/plain".to_string()],
        required: false,
    });
    body.stdout = Some(StreamSpec {
        doc: Doc::default(),
        mime: Vec::new(),
        required: true,
    });
    body.stderr = Some(StreamSpec {
        doc: Doc {
            summary: "diagnostics".to_string(),
            description: String::new(),
            examples: Vec::new(),
        },
        mime: vec!["application/octet-stream".to_string()],
        required: false,
    });

    let mut node = root("tool");
    node.aliases = vec!["t".to_string()];
    node.globals = Globals {
        options: vec![scalar_option("config", color_ref)],
        flags: vec![bool_flag("debug")],
    };
    node.subcommands = vec![CommandIndex(1)];
    node.body = Some(body);

    let child = root("sub");

    Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree {
            nodes: vec![node, child],
        },
        schema,
    }
}
