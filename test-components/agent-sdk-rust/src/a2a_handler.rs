use golem_rust::agentic::{AgentStream, Multimodal, StandardPart, TaskUpdate, spawn_local};
use golem_rust::schema::{FromSchema, IntoSchema};
use golem_rust::{FromWire, IntoWire, WireSchema, agent_definition, agent_implementation};

/// The declared errors of the A2A handler. `rejected` is the case that
/// completes an A2A task as rejected.
#[derive(IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
#[schema(rename_all = "kebab-case")]
pub enum HandlerError {
    Rejected(String),
    Unavailable(String),
}

#[agent_definition(serial = true, a2a(
    handler = "on_message",
    accepts = ["text/plain"],
    produces = ["text/plain", "application/json"],
    skills = [skill(id = "echo", name = "Echo", tags = ["test"], examples = ["hello"])]
))]
pub trait A2aHandlerAgent {
    fn new(name: String) -> Self;

    /// Echoes the message with a count of the messages handled so far. A
    /// message whose first part is the text `reject` is rejected.
    fn on_message(&mut self, message: Multimodal) -> Result<Multimodal, HandlerError>;

    /// Streams `count` progress updates and then the last part of artifact
    /// `result`.
    fn updates(&self, count: u32, delay_ms: u64) -> AgentStream<TaskUpdate>;

    fn handled(&self) -> u32;
}

pub struct A2aHandlerAgentImpl {
    handled: u32,
}

#[agent_implementation]
impl A2aHandlerAgent for A2aHandlerAgentImpl {
    fn new(_name: String) -> Self {
        Self { handled: 0 }
    }

    fn on_message(&mut self, message: Multimodal) -> Result<Multimodal, HandlerError> {
        let mut parts = message.into_items();
        if let Some(StandardPart::Text { text, .. }) = parts.first()
            && text == "reject"
        {
            return Err(HandlerError::Rejected(
                "rejected by the handler".to_string(),
            ));
        }
        self.handled += 1;
        parts.push(StandardPart::data(format!(
            r#"{{"handled":{}}}"#,
            self.handled
        )));
        Ok(Multimodal::new(parts))
    }

    fn updates(&self, count: u32, delay_ms: u64) -> AgentStream<TaskUpdate> {
        let (mut writer, stream) = AgentStream::new();
        spawn_local(async move {
            for i in 0..count {
                if delay_ms != 0 {
                    golem_rust::wasip3::clocks::monotonic_clock::wait_for(
                        delay_ms.saturating_mul(1_000_000),
                    )
                    .await;
                }
                let update = TaskUpdate::progress([StandardPart::text(format!("step-{i}"))]);
                if writer.write_one(update).await.is_err() {
                    return;
                }
            }
            let last = TaskUpdate::Artifact {
                id: "result".to_string(),
                parts: vec![
                    StandardPart::text("done"),
                    StandardPart::binary(vec![1, 2, 3], "image/png"),
                ],
                append: true,
                last: true,
            };
            let _ = writer.write_one(last).await;
            let _ = writer.close().await;
        });
        stream
    }

    fn handled(&self) -> u32 {
        self.handled
    }
}
