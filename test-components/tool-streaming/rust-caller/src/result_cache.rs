use cache_probe_tool_guest_client::CacheProbeClient;
use futures::channel::oneshot;
use futures_concurrency::future::Join;
use golem_rust::{agent_definition, agent_implementation, read_only};
use std::cell::RefCell;
use std::rc::Rc;

/// Runs steps against `cache-probe` in one invocation. A step is `<command>:<file>`, or
/// `write:<file>=<content>` for a write by the agent itself. `read-twice-at-once` makes two calls
/// before it waits for either. `read-after-return` starts a read that the invocation makes after it
/// returned its results, and `take-read-after-return` gives the result of that read.
/// `read-when-woken` leaves a task that makes such a read only when `wake` runs.
#[agent_definition(serial = true)]
pub trait ToolCacheCaller {
    fn new(name: String) -> Self;

    /// The result of each step that is a tool call.
    async fn run(&self, steps: Vec<String>) -> Vec<String>;

    #[read_only]
    fn wake(&self) -> bool;
}

struct ToolCacheCallerImpl {
    read_after_return: Rc<RefCell<Option<String>>>,
    waiting: RefCell<Option<oneshot::Sender<()>>>,
}

#[agent_implementation]
impl ToolCacheCaller for ToolCacheCallerImpl {
    fn new(_name: String) -> Self {
        Self {
            read_after_return: Rc::default(),
            waiting: RefCell::default(),
        }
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
                "read-after-return" => {
                    let read_after_return = self.read_after_return.clone();
                    golem_rust::agentic::spawn_local(async move {
                        golem_rust::wasip3::clocks::monotonic_clock::wait_for(500_000_000).await;
                        let result = CacheProbeClient::new().read(file).await;
                        *read_after_return.borrow_mut() =
                            Some(result.unwrap_or_else(|error| format!("{error:?}")));
                    });
                    continue;
                }
                "read-when-woken" => {
                    let read_after_return = self.read_after_return.clone();
                    let (wake, woken) = oneshot::channel();
                    self.waiting.replace(Some(wake));
                    golem_rust::agentic::spawn_local(async move {
                        woken.await.expect("the agent wakes the task");
                        let result = CacheProbeClient::new().read(file).await;
                        *read_after_return.borrow_mut() =
                            Some(result.unwrap_or_else(|error| format!("{error:?}")));
                    });
                    continue;
                }
                "take-read-after-return" => {
                    let result = self.read_after_return.borrow_mut().take();
                    Ok(result.expect("an earlier invocation read after its return"))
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

    fn wake(&self) -> bool {
        self.waiting
            .take()
            .is_some_and(|waiting| waiting.send(()).is_ok())
    }
}
