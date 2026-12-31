use golem_rust::agentic::{AgentStream, spawn_local};
use golem_rust::{
    FromSchema, FromWire, IntoSchema, IntoWire, WireSchema, agent_definition, agent_implementation,
    endpoint,
};

/// The second revision names the output stream `events`. The first one (`agent-updates-v1`)
/// names it `items`.
#[derive(IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub struct RenamedOutput {
    pub label: String,
    pub events: AgentStream<String>,
}

#[agent_definition(serial = true, mount = "/sse-rename-agents/{id}")]
pub trait SseRenameTest {
    fn new(id: String) -> Self;

    #[endpoint(get = "/stream", mode = "sse")]
    fn stream(&self) -> RenamedOutput;

    #[endpoint(get = "/revision")]
    fn revision(&self) -> u32;
}

struct SseRenameTestImpl;

#[agent_implementation]
impl SseRenameTest for SseRenameTestImpl {
    fn new(_id: String) -> Self {
        Self
    }

    fn stream(&self) -> RenamedOutput {
        let (mut writer, events) = AgentStream::new();
        spawn_local(async move {
            for i in 1..=3 {
                writer.write_one(format!("item-{i}")).await.unwrap();
            }
            writer.close().await.unwrap();
        });
        RenamedOutput {
            label: "report".to_string(),
            events,
        }
    }

    fn revision(&self) -> u32 {
        2
    }
}
