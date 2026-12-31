use golem_common::model::AgentId;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::oneshot;
use tracing::field::{Field, Visit};
use tracing_subscriber::Registry;
use tracing_subscriber::layer::{Context, Layer};

const TARGET: &str = "golem_worker_executor::worker::invocation_loop";
const MESSAGE: &str = "Invocation queue loop sleeping for a delayed restart";

struct Interest {
    token: Arc<()>,
    send: oneshot::Sender<()>,
}

#[derive(Clone, Default)]
struct Collector(Arc<Mutex<HashMap<String, Interest>>>);

fn collector() -> &'static Collector {
    static COLLECTOR: OnceLock<Collector> = OnceLock::new();
    COLLECTOR.get_or_init(Collector::default)
}

pub fn layer() -> Box<dyn Layer<Registry> + Send + Sync> {
    collector()
        .clone()
        .with_filter(crate::test_observer_filter(|metadata| {
            metadata.is_event() && metadata.target() == TARGET
        }))
        .boxed()
}

pub struct Subscription {
    collector: Collector,
    agent: String,
    token: Arc<()>,
    receive: oneshot::Receiver<()>,
}

impl Subscription {
    pub async fn entered(&mut self) -> Result<(), oneshot::error::RecvError> {
        (&mut self.receive).await
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut interests = self.collector.0.lock().unwrap();
        if interests
            .get(&self.agent)
            .is_some_and(|interest| Arc::ptr_eq(&interest.token, &self.token))
        {
            interests.remove(&self.agent);
        }
    }
}

/// Observes the event that the invocation loop of the agent emits when it enters the wait for a
/// delayed retry. After this event, the loop reads commands only in that wait.
pub fn delayed_retry(agent: &AgentId) -> Subscription {
    let agent = agent.to_string();
    let (send, receive) = oneshot::channel();
    let token = Arc::new(());
    let collector = collector();
    let mut interests = collector.0.lock().unwrap();
    assert!(
        !interests.contains_key(&agent),
        "duplicate delayed-retry interest"
    );
    interests.insert(
        agent.clone(),
        Interest {
            token: token.clone(),
            send,
        },
    );
    Subscription {
        collector: collector.clone(),
        agent,
        token,
        receive,
    }
}

#[derive(Default)]
struct Fields {
    agent: Option<String>,
    message: Option<String>,
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "agent_id" => self.agent = Some(value.to_owned()),
            "message" => self.message = Some(value.to_owned()),
            _ => {}
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if matches!(field.name(), "agent_id" | "message") {
            self.record_str(field, &format!("{value:?}"));
        }
    }
}

impl<S: tracing::Subscriber> Layer<S> for Collector {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        if event.metadata().target() != TARGET {
            return;
        }
        let mut fields = Fields::default();
        event.record(&mut fields);
        if fields.message.as_deref() != Some(MESSAGE) {
            return;
        }
        if let Some(agent) = fields.agent {
            let interest = self.0.lock().unwrap().remove(&agent);
            if let Some(interest) = interest {
                let _ = interest.send.send(());
            }
        }
    }
}
