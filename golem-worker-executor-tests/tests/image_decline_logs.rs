//! The postponed runtime images that the executor logs, by agent.

use golem_common::model::{AgentId, Timestamp};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tracing::field::{Field, Visit};
use tracing_subscriber::Registry;
use tracing_subscriber::layer::{Context, Layer};

const TARGET: &str = "golem_worker_executor::worker::invocation_loop::snapshots";
const MESSAGE: &str = "Declined the runtime image capture; no snapshot this interval";

struct PostponedImage {
    at: Timestamp,
    reason: String,
}

#[derive(Clone, Default)]
struct Collector(Arc<Mutex<HashMap<String, UnboundedSender<PostponedImage>>>>);

fn collector() -> &'static Collector {
    static COLLECTOR: OnceLock<Collector> = OnceLock::new();
    COLLECTOR.get_or_init(Collector::default)
}

pub fn layer() -> Box<dyn Layer<Registry> + Send + Sync> {
    collector()
        .clone()
        .with_filter(crate::test_observer_filter(|metadata| {
            metadata.is_event()
                && metadata.target() == TARGET
                && *metadata.level() == tracing::Level::INFO
        }))
        .boxed()
}

/// The postponed images of one agent since the subscription.
pub struct Subscription {
    agent: String,
    receive: UnboundedReceiver<PostponedImage>,
}

impl Subscription {
    /// Waits for an image that was postponed at `since` or later for a reason that contains
    /// `reason`.
    pub async fn postponed(&mut self, since: Timestamp, reason: &str) {
        while let Some(image) = self.receive.recv().await {
            if image.at >= since && image.reason.contains(reason) {
                return;
            }
        }
        unreachable!("the collector keeps the sender until the subscription is dropped");
    }

    /// The times of the images that were postponed and that no earlier call took.
    pub fn times(&mut self) -> Vec<Timestamp> {
        std::iter::from_fn(|| self.receive.try_recv().ok())
            .map(|image| image.at)
            .collect()
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        collector().0.lock().unwrap().remove(&self.agent);
    }
}

pub fn subscribe(agent: &AgentId) -> Subscription {
    let agent = agent.to_string();
    let (send, receive) = unbounded_channel();
    let previous = collector().0.lock().unwrap().insert(agent.clone(), send);
    assert!(previous.is_none(), "duplicate image log interest");
    Subscription { agent, receive }
}

#[derive(Default)]
struct Fields(HashMap<&'static str, String>);

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name(), format!("{value:?}"));
    }
}

impl<S: tracing::Subscriber> Layer<S> for Collector {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let mut field = |name| fields.0.remove(name);
        if field("message").as_deref() != Some(MESSAGE) {
            return;
        }
        if let (Some(agent), Some(reason)) = (field("agent_id"), field("reason"))
            && let Some(interest) = self.0.lock().unwrap().get(&agent)
        {
            let _ = interest.send(PostponedImage {
                at: Timestamp::now_utc(),
                reason,
            });
        }
    }
}
