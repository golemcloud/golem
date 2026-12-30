mod bindings {
    wit_bindgen::generate!({
        path: "../../sdks/rust/golem-rust/wit",
        inline: "package test:snapshot-decline; world snapshot-decline { import wasi:cli/stdout@0.3.0; export golem:agent/guest@2.0.0; export golem:api/save-snapshot@1.5.0; export golem:api/load-snapshot@1.5.0; }",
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
use bindings::wasi::cli0_3_0::stdout::ErrorCode;
use std::cell::{Cell, RefCell};

/// Both ends of a future.
type HeldFuture = (
    wit_bindgen::FutureReader<Result<(), ErrorCode>>,
    wit_bindgen::FutureWriter<Result<(), ErrorCode>>,
);
/// Both ends of a stream.
type HeldStream = (wit_bindgen::StreamWriter<u8>, wit_bindgen::StreamReader<u8>);

thread_local! {
    static COUNT: Cell<u32> = const { Cell::new(0) };
    static DECLINE: Cell<bool> = const { Cell::new(true) };
    /// The agent holds it at idle between `hold_future` and `use_future`.
    static HELD_FUTURE: RefCell<Option<HeldFuture>> = const { RefCell::new(None) };
    /// The agent holds it at idle between `hold_stream` and `use_stream`.
    static HELD_STREAM: RefCell<Option<HeldStream>> = const { RefCell::new(None) };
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
        methods: [
            "increment",
            "allow",
            "decline",
            "get",
            "hold_future",
            "use_future",
            "hold_stream",
            "use_stream",
        ]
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
        snapshotting: Snapshotting::Enabled(EnabledSnapshotting {
            trigger: SnapshottingConfig::Default,
            kind: None,
        }),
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
                println!("declining the next snapshot");
                DECLINE.set(true);
                COUNT.get()
            }
            "get" => COUNT.get(),
            "hold_future" => {
                let (writer, reader) = bindings::wit_future::new(|| Ok(()));
                HELD_FUTURE.set(Some((reader, writer)));
                COUNT.get()
            }
            // The writer learns that the reader is gone. A component cannot send a value of this
            // type to itself.
            "use_future" => {
                let (reader, writer) = HELD_FUTURE.take().expect("a held future");
                drop(reader);
                assert!(writer.write(Err(ErrorCode::Pipe)).await.is_err());
                COUNT.get()
            }
            "hold_stream" => {
                HELD_STREAM.set(Some(bindings::wit_stream::new::<u8>()));
                COUNT.get()
            }
            // Sends the count through the held stream.
            "use_stream" => {
                let (mut writer, mut reader) = HELD_STREAM.take().expect("a held stream");
                let count = u8::try_from(COUNT.get()).expect("a small count");
                wit_bindgen::spawn_local(async move {
                    writer.write_one(count).await;
                });
                u32::from(reader.next().await.expect("the count"))
            }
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
