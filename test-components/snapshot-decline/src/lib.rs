mod bindings {
    wit_bindgen::generate!({
        path: "../../sdks/rust/golem-rust/wit",
        inline: "package test:snapshot-decline; world snapshot-decline { export golem:agent/guest@2.0.0; export golem:api/save-snapshot@1.5.0; export golem:api/load-snapshot@1.5.0; }",
        world: "test:snapshot-decline/snapshot-decline",
        generate_all,
    });
}

use bindings::exports::golem::{
    agent::guest,
    api::{load_snapshot, save_snapshot},
};
use bindings::golem::agent::common::*;
use bindings::golem::core::types::*;
use bindings::golem::core::types::{MetadataEnvelope, SchemaGraph, SchemaValueTree};
use std::cell::Cell;
use std::io::Write;

thread_local! {
    static COUNT: Cell<u32> = const { Cell::new(0) };
    static DECLINE: Cell<bool> = const { Cell::new(true) };
    static TRAP: Cell<bool> = const { Cell::new(false) };
}

struct Component;
bindings::export!(Component with_types_in bindings);

fn definition() -> AgentType {
    AgentType {
        type_name: "SnapshotDecline".into(),
        kind: AgentTypeKind::Regular,
        description: String::new(),
        source_language: "rust".into(),
        schema: SchemaGraph {
            type_nodes: vec![SchemaTypeNode {
                body: SchemaTypeBody::U32Type(None),
                metadata: MetadataEnvelope {
                    doc: None,
                    aliases: vec![],
                    examples: vec![],
                    deprecated: None,
                    role: None,
                },
            }],
            defs: vec![],
            root: 0,
        },
        constructor: AgentConstructor {
            name: None,
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::Parameters(vec![]),
        },
        methods: ["increment", "allow", "decline", "trap", "get"]
            .into_iter()
            .map(|name| AgentMethod {
                name: name.into(),
                description: String::new(),
                prompt_hint: None,
                input_schema: InputSchema::Parameters(vec![]),
                output_schema: OutputSchema::Single(0),
                http_endpoint: vec![],
                read_only: None,
            })
            .collect(),
        dependencies: vec![],
        mode: AgentMode::Durable,
        serial: true,
        http_mount: None,
        a2a: None,
        snapshotting: Snapshotting::Enabled(SnapshottingConfig::Default),
        config: vec![],
    }
}

impl guest::Guest for Component {
    fn discover_agent_types() -> Result<Vec<AgentType>, AgentError> {
        Ok(vec![definition()])
    }

    fn get_definition() -> AgentType {
        definition()
    }

    async fn initialize(_: String, _: SchemaValueTree) -> Result<(), AgentError> {
        Ok(())
    }

    async fn invoke(
        method: String,
        _: SchemaValueTree,
    ) -> Result<Option<SchemaValueTree>, AgentError> {
        let value = match method.as_str() {
            "increment" => COUNT.with(|count| {
                count.set(count.get() + 1);
                count.get()
            }),
            "allow" => {
                DECLINE.set(false);
                COUNT.get()
            }
            "decline" => {
                DECLINE.set(true);
                COUNT.get()
            }
            "trap" => {
                TRAP.set(true);
                COUNT.get()
            }
            "get" => COUNT.get(),
            _ => return Err(AgentError::InvalidInput(method)),
        };
        Ok(Some(SchemaValueTree {
            value_nodes: vec![SchemaValueNode::U32Value(value)],
            root: 0,
        }))
    }
}

impl save_snapshot::Guest for Component {
    async fn save() -> Result<save_snapshot::Snapshot, String> {
        if TRAP.get() {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open("/saves")
                .and_then(|mut saves| saves.write_all(b"save\n"))
                .expect("the save must be recorded");
            panic!("snapshot save trapped");
        }
        if DECLINE.get() {
            println!("snapshot deliberately declined");
            Err("snapshot deliberately declined".into())
        } else {
            Ok(save_snapshot::Snapshot {
                payload: COUNT.get().to_le_bytes().to_vec(),
                mime_type: "application/octet-stream".into(),
            })
        }
    }
}

impl load_snapshot::Guest for Component {
    async fn load(snapshot: load_snapshot::Snapshot, _: SchemaValueTree) -> Result<(), String> {
        COUNT.set(u32::from_le_bytes(
            snapshot.payload.try_into().map_err(|_| "invalid counter")?,
        ));
        DECLINE.set(false);
        Ok(())
    }
}
