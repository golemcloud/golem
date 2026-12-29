use crate::raw_http;
use crate::raw_http::Method;
use golem_rust::agentic::spawn_local;
use golem_rust::bindings::golem::api::context::{
    Attribute, AttributeValue, Span, current_context, start_span,
};
use golem_rust::{agent_definition, agent_implementation};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

#[agent_definition(serial = true)]
pub trait InvocationContext {
    fn new(name: String) -> Self;
    async fn test1(&self);
    async fn test2(&self);
    fn test3(&self);
    fn span_roundtrip(&mut self) -> String;
    fn last_span(&self) -> String;
    fn mutate_finished_span(&self);
}

pub struct InvocationContextImpl {
    _name: String,
    last_span: String,
}

#[agent_implementation]
impl InvocationContext for InvocationContextImpl {
    fn new(name: String) -> Self {
        Self {
            _name: name,
            last_span: String::new(),
        }
    }

    async fn test1(&self) {
        broadcast_current_invocation_context("test1a");

        let other = InvocationContextClient::upsert("w2".to_string()).await;
        other.test2().await;
    }

    async fn test2(&self) {
        broadcast_current_invocation_context("test2a");

        let span = start_span("custom");
        span.set_attribute("x", &AttributeValue::String("1".to_string()));
        span.set_attribute("y", &AttributeValue::String("2".to_string()));

        let _span2 = start_span("custom2");
        _span2.set_attribute("z", &AttributeValue::String("3".to_string()));

        let other = InvocationContextClient::upsert("w1".to_string()).await;
        other
            .trigger_test3()
            .await
            .expect("failed to trigger test3");
    }

    fn test3(&self) {
        broadcast_current_invocation_context("test3a");
    }

    fn span_roundtrip(&mut self) -> String {
        let parent = current_context().span_id();
        let span = start_span("roundtrip");
        let started = span.started_at();
        span.set_attributes(&[
            Attribute {
                key: "x".into(),
                value: AttributeValue::String("first".into()),
            },
            Attribute {
                key: "x".into(),
                value: AttributeValue::String("last".into()),
            },
            Attribute {
                key: "y".into(),
                value: AttributeValue::String("other".into()),
            },
        ]);
        let ctx = current_context();
        let value = json!({
            "id": ctx.span_id(),
            "parent": ctx.parent().unwrap().span_id(),
            "started": [started.seconds, u64::from(started.nanoseconds)],
            "headers": ctx.trace_context_headers(),
            "x": match ctx.get_attribute("x", false).unwrap() { AttributeValue::String(value) => value },
            "y": match ctx.get_attribute("y", false).unwrap() { AttributeValue::String(value) => value },
        }).to_string();
        span.finish();
        span.finish();
        drop(span);
        assert_eq!(current_context().span_id(), parent);
        self.last_span = value.clone();
        value
    }

    fn last_span(&self) -> String {
        self.last_span.clone()
    }

    fn mutate_finished_span(&self) {
        let span = start_span("finished");
        span.finish();
        span.set_attribute("x", &AttributeValue::String("invalid".into()));
    }
}

#[agent_definition(serial = true)]
pub trait InvocationContextError {
    fn new(name: String) -> Self;
    fn trigger_error(&self);
}

pub struct InvocationContextErrorImpl {
    _name: String,
}

#[agent_implementation]
impl InvocationContextError for InvocationContextErrorImpl {
    fn new(name: String) -> Self {
        Self { _name: name }
    }

    fn trigger_error(&self) {
        let span = start_span("error-span");
        span.set_attribute("error-test", &AttributeValue::String("true".to_string()));
        broadcast_current_invocation_context("error-before-panic");
        panic!("intentional error for OTLP test");
    }
}

#[agent_definition(serial = true)]
pub trait InvocationContextRestart {
    fn new(name: String) -> Self;
    fn long_running(&mut self) -> u32;
}

pub struct InvocationContextRestartImpl {
    _name: String,
    count: u32,
}

#[agent_implementation]
impl InvocationContextRestart for InvocationContextRestartImpl {
    fn new(name: String) -> Self {
        Self {
            _name: name,
            count: 0,
        }
    }

    fn long_running(&mut self) -> u32 {
        self.count += 1;
        let span = start_span("restart-span");
        span.set_attribute(
            "invocation-count",
            &AttributeValue::String(self.count.to_string()),
        );
        broadcast_current_invocation_context("restart-before-sleep");
        std::thread::sleep(std::time::Duration::from_secs(10));
        broadcast_current_invocation_context("restart-after-sleep");
        self.count
    }
}

fn broadcast_current_invocation_context(from: &str) {
    let ctx = current_context();

    let trace_id = ctx.trace_id();
    let span_id = ctx.span_id();
    let trace_context_headers = Value::Object(
        ctx.trace_context_headers()
            .into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect(),
    );

    let mut spans = Vec::new();
    let mut current = ctx;
    loop {
        let attributes = current.get_attributes(false);
        let mut span = HashMap::new();
        for attribute in attributes {
            span.insert(
                attribute.key,
                match attribute.value {
                    AttributeValue::String(s) => s,
                },
            );
        }
        spans.push(span);
        if let Some(parent) = current.parent() {
            current = parent;
        } else {
            break;
        }
    }

    let body = json!({
        "from": from,
        "trace_id": trace_id,
        "span_id": span_id,
        "spans": spans,
        "headers": trace_context_headers
    });
    println!("Sending context {body} through HTTP");

    let port = std::env::var("PORT").unwrap_or("9999".to_string());

    let json = serde_json::to_vec(&body).expect("Failed to serialize invocation context");
    raw_http::request(
        Method::Post,
        &format!("localhost:{port}"),
        "/invocation-context",
        Some(&json),
        Some("application/json"),
    );
}

/// An agent whose invocations share a span resource: a task of a settled invocation ends the span
/// that another invocation started and passed to it.
#[agent_definition(serial = false)]
pub trait SharedSpan {
    fn new(name: String) -> Self;

    /// Spawns a task and returns at once. The task waits on in-guest state until `share_span`
    /// passes it a span. It then starts a span of its own and ends the passed one, with `finish` or
    /// by dropping it.
    fn leave_span_ender(&self, finish: bool);

    /// Starts a span below an outer one, passes it to the task of `leave_span_ender`, and waits
    /// until the task ended it. Returns the named checks of this invocation and of the task.
    async fn share_span(&self) -> Vec<(String, bool)>;

    /// The checks that `share_span` returned.
    fn span_checks(&self) -> Vec<(String, bool)>;

    /// Starts a span and calls this agent twice in it, then uses and ends the span. Returns the
    /// named checks.
    async fn call_self_in_span(&self) -> Vec<(String, bool)>;

    /// The IDs of the current span and its ancestors.
    fn span_stack(&self) -> Vec<String>;
}

type Checks = Rc<RefCell<Vec<(String, bool)>>>;

#[derive(Default)]
struct SharedSpanImpl {
    name: String,
    pass: RefCell<Option<futures::channel::oneshot::Sender<Span>>>,
    ended: RefCell<Option<futures::channel::oneshot::Receiver<()>>>,
    checks: Checks,
}

fn record(checks: &Checks, check: &str, holds: bool) {
    checks.borrow_mut().push((check.to_string(), holds));
}

#[agent_implementation]
impl SharedSpan for SharedSpanImpl {
    fn new(name: String) -> Self {
        Self {
            name,
            ..Self::default()
        }
    }

    fn leave_span_ender(&self, finish: bool) {
        let (pass, passed) = futures::channel::oneshot::channel::<Span>();
        let (end, ended) = futures::channel::oneshot::channel::<()>();
        *self.pass.borrow_mut() = Some(pass);
        *self.ended.borrow_mut() = Some(ended);
        let checks = self.checks.clone();
        spawn_local(async move {
            let Ok(shared) = passed.await else {
                return;
            };
            let _own = start_span("own");
            let own_id = current_context().span_id();
            // Makes the span known to the invocation of this task.
            shared.set_attribute("user", &AttributeValue::String("task".to_string()));
            if finish {
                shared.finish();
            }
            drop(shared);
            record(
                &checks,
                "the task keeps its own current span",
                current_context().span_id() == own_id,
            );
            let _ = end.send(());
        });
    }

    async fn share_span(&self) -> Vec<(String, bool)> {
        let _outer = start_span("outer");
        let outer_id = current_context().span_id();
        let shared = start_span("shared");
        let captured = current_context();
        let shared_id = captured.span_id();
        let pass = self.pass.take().expect("no task waits");
        assert!(pass.send(shared).is_ok(), "the task waits");
        let ended = self.ended.take().expect("no task waits");
        ended.await.expect("the task ended the span");

        record(
            &self.checks,
            "the current span is the outer one",
            current_context().span_id() == outer_id,
        );
        let _child = start_span("child");
        record(
            &self.checks,
            "a new span is a child of the outer one",
            current_context().parent().map(|parent| parent.span_id()) == Some(outer_id),
        );
        record(
            &self.checks,
            "the captured context keeps the ended span",
            captured.span_id() == shared_id,
        );
        self.span_checks()
    }

    fn span_checks(&self) -> Vec<(String, bool)> {
        self.checks.borrow().clone()
    }

    async fn call_self_in_span(&self) -> Vec<(String, bool)> {
        let _outer = start_span("outer");
        let outer_id = current_context().span_id();
        let owned = start_span("owned");
        let owned_id = current_context().span_id();
        let checks = Checks::default();
        // The agent has ended the first nested invocation when it runs the second one.
        for _ in 0..2 {
            let mut client = SharedSpanClient::upsert(self.name.clone()).await;
            let nested = client.span_stack().await;
            record(
                &checks,
                "the nested invocation inherits the span",
                nested.contains(&owned_id),
            );
        }
        record(
            &checks,
            "the span stays current",
            current_context().span_id() == owned_id,
        );
        owned.set_attribute("user", &AttributeValue::String("owner".to_string()));
        record(
            &checks,
            "the span takes an attribute",
            current_context().get_attribute("user", false).is_some(),
        );
        owned.finish();
        record(
            &checks,
            "the outer span is current after the end of the span",
            current_context().span_id() == outer_id,
        );
        checks.take()
    }

    fn span_stack(&self) -> Vec<String> {
        std::iter::successors(Some(current_context()), |context| context.parent())
            .map(|context| context.span_id())
            .collect()
    }
}
