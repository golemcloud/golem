//! Monotonic diagnostics for explicitly observed invocations. Observation never gates execution.

use golem_common::model::AgentId;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id};
use tracing_subscriber::Registry;
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;

const OPLOG_TARGET: &str = "golem_worker_executor_test_utils::oplog_timing";

#[derive(Debug)]
struct Timeline {
    origin: Instant,
    phases: Vec<(Duration, String)>,
}

impl Timeline {
    fn record(&mut self, phase: String) {
        self.phases.push((self.origin.elapsed(), phase));
    }
}

type Captures = HashMap<String, Arc<Mutex<Timeline>>>;

#[derive(Clone, Default)]
struct Collector(Arc<Mutex<Captures>>);

fn collector() -> &'static Collector {
    static COLLECTOR: OnceLock<Collector> = OnceLock::new();
    COLLECTOR.get_or_init(Collector::default)
}

pub fn layer() -> Box<dyn Layer<Registry> + Send + Sync> {
    collector()
        .clone()
        .with_filter(crate::test_observer_filter(|metadata| {
            (metadata.is_event() && metadata.target() == OPLOG_TARGET)
                || (metadata.is_span()
                    && matches!(
                        (metadata.target(), metadata.name()),
                        (
                            "golem_worker_executor::worker::invocation_loop::invocation",
                            "invocation"
                        ) | (
                            "golem_worker_executor::worker::invocation",
                            "on_agent_invocation_started"
                        ) | (
                            "golem_worker_executor_test_utils",
                            "on_agent_invocation_success"
                        ) | (
                            _,
                            "p3_recovery_probe"
                                | "invoke_and_await_agent_impl"
                                | "invoke_and_await_target"
                                | "open_session_with"
                                | "get_latest_metadata"
                                | "get_metadata"
                                | "refresh_index"
                                | "enqueue_invocation"
                                | "invocation_queue_pickup"
                        )
                    ))
        }))
        .boxed()
}

/// Only the selected agent's probe is retained, and only until this guard is dropped.
pub struct Capture {
    collector: Collector,
    agent: String,
    component: Option<String>,
    timeline: Arc<Mutex<Timeline>>,
}

pub fn capture(
    agent: &AgentId,
    component: &golem_common::model::component::ComponentId,
) -> Capture {
    let mut capture = collector().capture(agent.to_string());
    let component = component.to_string();
    let previous = collector()
        .0
        .lock()
        .unwrap()
        .insert(component.clone(), capture.timeline.clone());
    assert!(previous.is_none(), "duplicate component timing capture");
    capture.component = Some(component);
    capture
}

impl Collector {
    fn capture(&self, agent: String) -> Capture {
        let timeline = Arc::new(Mutex::new(Timeline {
            origin: Instant::now(),
            phases: Vec::new(),
        }));
        let mut captures = self.0.lock().unwrap();
        assert!(!captures.contains_key(&agent), "duplicate timing capture");
        captures.insert(agent.clone(), timeline.clone());
        Capture {
            collector: self.clone(),
            agent,
            component: None,
            timeline,
        }
    }
}

impl Capture {
    /// Offset zero is the start of observation, just before the caller starts its stopwatch.
    pub fn report(&self) -> String {
        let timeline = self.timeline.lock().unwrap();
        timeline
            .phases
            .iter()
            .map(|(elapsed, phase)| format!("+{elapsed:?}: {phase}"))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let mut captures = self.collector.0.lock().unwrap();
        captures.remove(&self.agent);
        if let Some(component) = &self.component {
            captures.remove(component);
        }
    }
}

#[derive(Default)]
struct Fields(BTreeMap<&'static str, String>);

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name(), value.to_owned());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name(), format!("{value:?}"));
    }
}

struct ObservedSpan(Arc<Mutex<Timeline>>);

impl<S> Layer<S> for Collector
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        if self.0.lock().unwrap().is_empty() {
            return;
        }
        let mut fields = Fields::default();
        attrs.record(&mut fields);
        let direct = ["agent_id", "component_id"].into_iter().find_map(|field| {
            fields
                .0
                .get(field)
                .and_then(|id| self.0.lock().unwrap().get(id).cloned())
        });
        let timeline = direct.or_else(|| {
            ctx.span(id).and_then(|span| {
                span.parent().and_then(|parent| {
                    parent.scope().find_map(|span| {
                        span.extensions()
                            .get::<ObservedSpan>()
                            .map(|observed| observed.0.clone())
                    })
                })
            })
        });
        if let Some(timeline) = timeline {
            timeline.lock().unwrap().record(format!(
                "{} created {:?}",
                attrs.metadata().name(),
                fields.0
            ));
            ctx.span(id)
                .unwrap()
                .extensions_mut()
                .insert(ObservedSpan(timeline));
        }
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(&id)
            && let Some(observed) = span.extensions().get::<ObservedSpan>()
        {
            observed
                .0
                .lock()
                .unwrap()
                .record(format!("{} closed", span.name()));
        }
    }

    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        if event.metadata().target() != OPLOG_TARGET || self.0.lock().unwrap().is_empty() {
            return;
        }
        let mut fields = Fields::default();
        event.record(&mut fields);
        let timeline = fields
            .0
            .get("agent_id")
            .and_then(|agent| self.0.lock().unwrap().get(agent).cloned());
        if let Some(timeline) = timeline {
            fields.0.remove("agent_id");
            fields.0.remove("message");
            timeline.lock().unwrap().record(format!("{:?}", fields.0));
        }
    }
}

use test_r::test;

#[test]
fn capture_keeps_selected_agent_boundaries_and_invocation_children() {
    let collector = Collector::default();
    let capture = collector.capture("selected".to_owned());
    let subscriber = tracing_subscriber::registry().with(collector.clone());
    tracing::subscriber::with_default(subscriber, || {
        let invocation = tracing::info_span!("invocation", agent_id = "selected");
        let _invocation = invocation.enter();
        {
            let hook = tracing::info_span!("on_agent_invocation_started");
            let _hook = hook.enter();
        }
        // Delivery events can come from a different task, outside the invocation span.
        tracing::debug!(target: OPLOG_TARGET, parent: None,
            agent_id = "selected", kind = "CompletionDelivered", start_index = 17);
        tracing::debug!(target: OPLOG_TARGET, agent_id = "other", kind = "unrelated");
        let other = tracing::info_span!(parent: None, "invocation", agent_id = "other");
        let _other = other.enter();
        let hook = tracing::info_span!("unrelated_hook");
        let _hook = hook.enter();
    });
    let report = capture.report();
    assert!(report.contains("invocation created"), "{report}");
    assert!(
        report.contains("on_agent_invocation_started created"),
        "{report}"
    );
    assert!(
        report.contains("on_agent_invocation_started closed"),
        "{report}"
    );
    assert!(report.contains("CompletionDelivered"), "{report}");
    assert!(report.contains("17"), "{report}");
    assert!(!report.contains("unrelated"), "{report}");
    assert_eq!(report.matches("invocation created").count(), 1, "{report}");
    drop(capture);
    let next = collector.capture("selected".to_owned());
    assert!(next.report().is_empty());
    drop(next);
    assert!(collector.0.lock().unwrap().is_empty());
}
