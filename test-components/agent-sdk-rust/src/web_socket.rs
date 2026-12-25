use golem_rust::agentic::{AgentStream, spawn_local};
use golem_rust::{WebSocketMessage, agent_definition, agent_implementation, endpoint};
use std::sync::Mutex;

/// What the handlers of this agent read from their input streams.
static INPUT_LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn log_input(entry: impl Into<String>) {
    INPUT_LOG.lock().unwrap().push(entry.into());
}

#[agent_definition(mount = "/web-socket-agents/{name}")]
pub trait WebSocketAgent {
    fn new(name: String) -> Self;

    /// Sends every message back unchanged.
    #[endpoint(get = "/echo", mode = "webSocket")]
    fn echo(&self, input: AgentStream<WebSocketMessage>) -> AgentStream<WebSocketMessage>;

    /// Sends each number multiplied by `factor`, and waits `delay_ms` before it reads the next one.
    #[endpoint(get = "/scale/{factor}?delay_ms={delay_ms}", mode = "webSocket")]
    fn scale(&self, factor: u32, delay_ms: u64, input: AgentStream<u32>) -> AgentStream<u32>;

    /// Sends the numbers below `count`, and then traps.
    #[endpoint(get = "/fail-after/{count}", mode = "webSocket")]
    fn fail_after(&self, count: u32) -> AgentStream<u32>;

    /// The input that `scale` read: each number, and how each input stream ended.
    #[endpoint(get = "/input-log")]
    fn input_log(&self) -> Vec<String>;
}

struct WebSocketAgentImpl;

#[agent_implementation]
impl WebSocketAgent for WebSocketAgentImpl {
    fn new(_name: String) -> Self {
        Self
    }

    fn echo(&self, mut input: AgentStream<WebSocketMessage>) -> AgentStream<WebSocketMessage> {
        let (mut writer, output) = AgentStream::new();
        spawn_local(async move {
            while let Some(Ok(message)) = input.next().await {
                if writer.write_one(message).await.is_err() {
                    return;
                }
            }
            let _ = writer.close().await;
        });
        output
    }

    fn scale(&self, factor: u32, delay_ms: u64, mut input: AgentStream<u32>) -> AgentStream<u32> {
        let (mut writer, output) = AgentStream::new();
        spawn_local(async move {
            // A lost connection drops the output, and the input is still read to its end.
            let mut connected = true;
            loop {
                match input.next().await {
                    Some(Ok(value)) => {
                        log_input(value.to_string());
                        connected = connected && writer.write_one(value * factor).await.is_ok();
                    }
                    Some(Err(error)) => {
                        log_input(format!("error: {error:?}"));
                        break;
                    }
                    None => {
                        log_input("end");
                        break;
                    }
                }
                if delay_ms > 0 {
                    golem_rust::wasip3::clocks::monotonic_clock::wait_for(delay_ms * 1_000_000)
                        .await;
                }
            }
            let _ = writer.close().await;
        });
        output
    }

    fn fail_after(&self, count: u32) -> AgentStream<u32> {
        let (mut writer, output) = AgentStream::new();
        spawn_local(async move {
            for value in 0..count {
                writer.write_one(value).await.unwrap();
            }
            panic!("web socket producer trap");
        });
        output
    }

    fn input_log(&self) -> Vec<String> {
        INPUT_LOG.lock().unwrap().clone()
    }
}
