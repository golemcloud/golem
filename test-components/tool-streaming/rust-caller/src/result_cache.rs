use cache_probe_tool_guest_client::CacheProbeClient;
use futures_concurrency::future::Join;
use golem_rust::{agent_definition, agent_implementation};

/// Runs steps against `cache-probe` in one invocation. A step is `<command>:<file>`, or
/// `write:<file>=<content>` for a write by the agent itself. `read-twice-at-once` makes two calls
/// before it waits for either.
#[agent_definition]
pub trait ToolCacheCaller {
    fn new(name: String) -> Self;

    /// The result of each step that is a tool call.
    async fn run(&self, steps: Vec<String>) -> Vec<String>;
}

struct ToolCacheCallerImpl;

#[agent_implementation]
impl ToolCacheCaller for ToolCacheCallerImpl {
    fn new(_name: String) -> Self {
        Self
    }

    async fn run(&self, steps: Vec<String>) -> Vec<String> {
        let probe = CacheProbeClient::new();
        let mut results = Vec::new();
        for step in steps {
            let (command, name) = step.split_once(':').expect("a step names a file");
            let file = name.to_string();
            let result = match command {
                "write" => {
                    let (name, content) = name.split_once('=').expect("a write has a content");
                    std::fs::write(format!("/{name}"), content).expect("write the agent's file");
                    continue;
                }
                "read" => probe.read(file).await.map_err(|error| format!("{error:?}")),
                "read-twice-at-once" => {
                    let (first, second) = (probe.read(file.clone()), probe.read(file)).join().await;
                    results.push(first.unwrap_or_else(|error| format!("{error:?}")));
                    second.map_err(|error| format!("{error:?}"))
                }
                "read-briefly" => probe
                    .read_briefly(file)
                    .await
                    .map_err(|error| format!("{error:?}")),
                "read-without-ttl" => probe
                    .read_without_ttl(file)
                    .await
                    .map_err(|error| format!("{error:?}")),
                "read-idempotently" => probe
                    .read_idempotently(file)
                    .await
                    .map_err(|error| format!("{error:?}")),
                "fail" => probe.fail(file).await.map_err(|error| format!("{error:?}")),
                "write-as-reader" => probe
                    .write_as_reader(file)
                    .await
                    .map_err(|error| format!("{error:?}")),
                "relay" => probe
                    .relay(file)
                    .await
                    .map_err(|error| format!("{error:?}")),
                other => panic!("unknown step {other}"),
            };
            results.push(result.unwrap_or_else(|error| error));
        }
        results
    }
}
