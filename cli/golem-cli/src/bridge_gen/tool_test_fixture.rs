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

use golem_common::schema::graph::SchemaGraph;
use golem_common::schema::graph::SchemaTypeDef;
use golem_common::schema::metadata::TypeId;
use golem_common::schema::schema_type::SchemaType;
use golem_common::schema::tool::{
    BoolFlagShape, CommandBody, CommandIndex, CommandTree, Doc, ErrorCase, ErrorKind, FlagShape,
    FlagSpec, Globals, OptionShape, OptionSpec, Positional, Positionals, ResultSpec, StreamSpec,
    TailPositional,
};
use golem_common::schema::tool::{CommandNode, Tool};

pub(super) fn doc(summary: &str) -> Doc {
    Doc {
        summary: summary.to_string(),
        description: String::new(),
        examples: vec![],
    }
}

pub(super) fn body() -> CommandBody {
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

pub(super) fn node(name: &str) -> CommandNode {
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

pub(super) fn grep_tool() -> Tool {
    let color_type = TypeId::from("color-mode");
    let color_ref = SchemaType::ref_to(color_type.clone());
    let mut root = node("grep");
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
        result: Some(ResultSpec {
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
        ],
        ..body()
    });
    let mut replace = node("replace");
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
