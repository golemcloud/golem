use golem_common::model::AgentId;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::oneshot;
use tracing::field::{Field, Visit};
use tracing_subscriber::Registry;
use tracing_subscriber::layer::{Context, Layer};

const TARGET: &str = "golem_worker_executor::worker::invocation_loop::snapshots";

struct Interest {
    token: Arc<()>,
    send: oneshot::Sender<String>,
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
            metadata.is_event()
                && metadata.target() == TARGET
                && *metadata.level() == tracing::Level::WARN
        }))
        .boxed()
}

pub struct Subscription {
    agent: String,
    token: Arc<()>,
    receive: oneshot::Receiver<String>,
}

impl Subscription {
    pub async fn error(&mut self) -> Result<String, oneshot::error::RecvError> {
        (&mut self.receive).await
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut interests = collector().0.lock().unwrap();
        if interests
            .get(&self.agent)
            .is_some_and(|interest| Arc::ptr_eq(&interest.token, &self.token))
        {
            interests.remove(&self.agent);
        }
    }
}

pub fn subscribe(agent: &AgentId) -> Subscription {
    let agent = agent.to_string();
    let (send, receive) = oneshot::channel();
    let token = Arc::new(());
    let mut interests = collector().0.lock().unwrap();
    assert!(
        !interests.contains_key(&agent),
        "duplicate snapshot log interest"
    );
    interests.insert(
        agent.clone(),
        Interest {
            token: token.clone(),
            send,
        },
    );
    Subscription {
        agent,
        token,
        receive,
    }
}

#[derive(Default)]
struct Fields {
    agent: Option<String>,
    error: Option<String>,
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "agent_id" => self.agent = Some(value.to_owned()),
            "error" => self.error = Some(value.to_owned()),
            _ => {}
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if matches!(field.name(), "agent_id" | "error") {
            self.record_str(field, &format!("{value:?}"));
        }
    }
}

impl<S: tracing::Subscriber> Layer<S> for Collector {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        if event.metadata().target() != TARGET || *event.metadata().level() != tracing::Level::WARN
        {
            return;
        }
        let mut fields = Fields::default();
        event.record(&mut fields);
        if let (Some(agent), Some(error)) = (fields.agent, fields.error)
            && let Some(interest) = self.0.lock().unwrap().remove(&agent)
        {
            let _ = interest.send.send(error);
        }
    }
}
