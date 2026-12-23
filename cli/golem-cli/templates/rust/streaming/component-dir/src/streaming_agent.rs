use golem_rust::agentic::{AgentStream, Config, Secret, spawn_local};
use golem_rust::durable_streams::{
    DurableStreamWriter, ExternalDurableStream, ReadOptions, WriteOptions,
};
use golem_rust::{ConfigSchema, agent_definition, agent_implementation, endpoint};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

#[derive(ConfigSchema)]
pub struct StreamingConfig {
    #[config_schema(secret)]
    pub external_auth: Secret<String>,
}

#[agent_definition(mount = "/durable-stream-agents/{name}")]
pub trait StreamingAgent {
    fn new(name: String, #[agent_config] config: Config<StreamingConfig>) -> Self;

    async fn sum(&self, input: AgentStream<u32>) -> u32;

    fn produce(&self) -> AgentStream<u32>;

    fn transform(&self, prefix: String, input: AgentStream<u32>) -> AgentStream<String>;

    fn nested(&self) -> AgentStream<AgentStream<u32>>;

    fn recoverable(&self) -> AgentStream<Result<u32, String>>;

    fn status(&self) -> String;

    #[endpoint(put = "/echo", durable_streams(input("input"), output("$result")))]
    fn durable_echo(&self, input: AgentStream<String>) -> AgentStream<String>;

    async fn append_external(
        &self,
        url: String,
        producer_id: String,
        values: Vec<String>,
        close: bool,
    ) -> Option<String>;

    async fn read_external(&self, url: String) -> Vec<String>;
}

struct StreamingAgentImpl {
    auth: Arc<golem_rust::schema::wit::wire::Secret>,
    cancelled_producers: Rc<Cell<u32>>,
}

fn stream<T>(values: Vec<T>, cancelled_producers: Rc<Cell<u32>>) -> AgentStream<T>
where
    T: golem_rust::IntoWire + golem_rust::FromWire + 'static,
{
    let (mut writer, stream) = AgentStream::new();
    spawn_local(async move {
        for value in values {
            // Dropping the reader makes the next write fail, which is how a
            // producer observes consumer cancellation.
            if writer.write_one(value).await.is_err() {
                cancelled_producers.set(cancelled_producers.get() + 1);
                break;
            }
        }
        let _ = writer.close().await;
    });
    stream
}

#[agent_implementation]
impl StreamingAgent for StreamingAgentImpl {
    fn new(_name: String, #[agent_config] config: Config<StreamingConfig>) -> Self {
        let handle = config
            .get()
            .expect("config access failed")
            .external_auth
            .handle()
            .expect("secret capability access failed");
        Self {
            auth: Arc::new(
                handle
                    .take()
                    .expect("secret capability already transferred"),
            ),
            cancelled_producers: Rc::new(Cell::new(0)),
        }
    }

    async fn sum(&self, input: AgentStream<u32>) -> u32 {
        input
            .collect()
            .await
            .expect("the input stream should close normally")
            .into_iter()
            .sum()
    }

    fn produce(&self) -> AgentStream<u32> {
        stream(vec![1, 2, 3], self.cancelled_producers.clone())
    }

    fn transform(&self, prefix: String, mut input: AgentStream<u32>) -> AgentStream<String> {
        let (mut writer, output) = AgentStream::new();
        let cancelled_producers = self.cancelled_producers.clone();
        spawn_local(async move {
            while let Some(value) = input.next().await {
                let value = match value {
                    Ok(value) => value,
                    Err(error) => {
                        let failure =
                            golem_rust::schema::try_into_typed_schema_value(&error.to_string())
                                .expect("a stream error message is a valid schema value");
                        let _ = writer
                            .finish(Err(golem_rust::agentic::StreamError::Failed(Box::new(
                                failure,
                            ))))
                            .await;
                        return;
                    }
                };
                if writer.write_one(format!("{prefix}:{value}")).await.is_err() {
                    // The output consumer stopped early; dropping `input`
                    // propagates cancellation to its producer.
                    cancelled_producers.set(cancelled_producers.get() + 1);
                    break;
                }
            }
            let _ = writer.close().await;
        });
        output
    }

    fn nested(&self) -> AgentStream<AgentStream<u32>> {
        stream(
            vec![
                stream(vec![10, 20], self.cancelled_producers.clone()),
                stream(vec![30, 40], self.cancelled_producers.clone()),
            ],
            self.cancelled_producers.clone(),
        )
    }

    fn recoverable(&self) -> AgentStream<Result<u32, String>> {
        stream(
            vec![
                Ok(1),
                Err("this item could not be produced".to_string()),
                Ok(2),
            ],
            self.cancelled_producers.clone(),
        )
    }

    fn status(&self) -> String {
        format!(
            "ready ({} cancelled producers)",
            self.cancelled_producers.get()
        )
    }

    fn durable_echo(&self, input: AgentStream<String>) -> AgentStream<String> {
        let (mut writer, output) = AgentStream::new();
        spawn_local(async move {
            let mut input = input;
            while let Some(value) = input.next().await {
                let value = match value {
                    Ok(value) => value,
                    Err(error) => {
                        let failure =
                            golem_rust::schema::try_into_typed_schema_value(&error.to_string())
                                .expect("a stream error message is a valid schema value");
                        let _ = writer
                            .finish(Err(golem_rust::agentic::StreamError::Failed(Box::new(
                                failure,
                            ))))
                            .await;
                        return;
                    }
                };
                if writer.write_one(format!("echo:{value}")).await.is_err() {
                    break;
                }
            }
            let _ = writer.close().await;
        });
        output
    }

    async fn append_external(
        &self,
        url: String,
        producer_id: String,
        values: Vec<String>,
        close: bool,
    ) -> Option<String> {
        let mut writer = DurableStreamWriter::new(
            url,
            "application/json",
            WriteOptions {
                producer_id: Some(producer_id),
                auth: Some(self.auth.clone()),
                ..WriteOptions::default()
            },
        )
        .await
        .expect("failed to create external Durable Stream writer");
        writer
            .append_json(&values, close)
            .await
            .map(|receipt| receipt.next_offset)
            .expect("failed to append external Durable Stream")
    }

    async fn read_external(&self, url: String) -> Vec<String> {
        let mut stream = ExternalDurableStream::<String>::json(
            url,
            ReadOptions {
                auth: Some(self.auth.clone()),
                ..ReadOptions::default()
            },
        )
        .await;
        let mut values = Vec::new();
        while let Some(value) = stream
            .next()
            .await
            .expect("failed to read external Durable Stream")
        {
            values.push(value);
        }
        values
    }
}
