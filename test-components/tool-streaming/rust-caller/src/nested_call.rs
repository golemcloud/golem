use futures_concurrency::prelude::*;
use golem_rust::agentic::{InputStream, spawn_local};
use golem_rust::golem_agentic::golem::tool::host::{
    self as host, ToolOutput, ToolRpc, ToolStdin,
};
use golem_rust::schema::wit::wire::{RpcError, SchemaValueTree, TypedSchemaValue};
use std::cell::{Cell, RefCell};
use std::future::{Future, poll_fn};
use std::rc::Rc;
use std::task::{Poll, Waker};

/// The value of a tool result, or `None` when the command declares no result.
pub(super) type ToolValue = Option<SchemaValueTree>;
type Terminal = Result<Rc<ToolValue>, Rc<RpcError>>;
type CallTask = wit_bindgen::JoinHandle<Result<ToolValue, RpcError>>;

#[derive(Default)]
struct State {
    terminal: RefCell<Option<Terminal>>,
    task: RefCell<Option<CallTask>>,
    started: Cell<bool>,
    observers: RefCell<Vec<Waker>>,
}

impl State {
    fn wake_observers(&self) {
        for observer in self.observers.borrow_mut().drain(..) {
            observer.wake();
        }
    }

    fn register(&self, waker: &Waker) {
        let mut observers = self.observers.borrow_mut();
        if !observers.iter().any(|observer| observer.will_wake(waker)) {
            observers.push(waker.clone());
        }
    }
}

// Observation owns neither the native import nor its cancellation lifetime. Dropping all
// observers leaves the spawned nested call running with its original authority.
pub(super) struct NestedCall(Rc<State>);

impl NestedCall {
    pub(super) fn cancel(&self) {
        if let Some(task) = self.0.task.borrow_mut().as_mut() {
            task.cancel();
        }
    }

    // A caller that returns without another await uses this barrier to start the import
    // while its invocation authority is still active, using the task's real executor waker.
    pub(super) async fn started(&self) {
        poll_fn(|cx| {
            if self.0.started.get() || self.0.terminal.borrow().is_some() {
                Poll::Ready(())
            } else {
                self.0.register(cx.waker());
                Poll::Pending
            }
        })
        .await;
    }

    pub(super) async fn observe(&self) -> Terminal {
        poll_fn(|cx| {
            if let Some(result) = self.0.terminal.borrow().as_ref() {
                return Poll::Ready(result.clone());
            }
            self.0.register(cx.waker());
            Poll::Pending
        })
        .await
    }
}

pub(super) struct Rpc;

impl Rpc {
    pub(super) fn create(name: &str) -> Result<Rc<ToolRpc>, RpcError> {
        ToolRpc::create(name).map(Rc::new)
    }
}

pub(super) trait NestedRpc {
    fn start_nested(
        &self,
        path: &[String],
        input: TypedSchemaValue,
        stdin: Option<ToolStdin>,
        stdout: Option<ToolOutput>,
        stderr: Option<ToolOutput>,
    ) -> NestedCall;

    // Only for the fixture commands that declare stdout and no stderr. The reader is
    // drained concurrently and both stream and execution failures fail the fixture.
    async fn start_stdout_drained(
        &self,
        path: &[String],
        input: TypedSchemaValue,
        stdin: Option<ToolStdin>,
    ) -> NestedCall {
        let (target, stdout) = host::create_output().await;
        let call = self.start_nested(path, input, stdin, Some(target), None);
        let checked = NestedCall(Rc::clone(&call.0));
        spawn_local(async move {
            let (result, _) = (checked.observe(), drain_stdout(stdout)).join().await;
            result.expect("stdout-drained nested fixture call succeeds");
        });
        call.started().await;
        call
    }
}

async fn drain_stdout(mut stdout: InputStream) {
    while let Some(chunk) = stdout.next().await {
        chunk.expect("drain nested fixture stdout");
    }
}

impl NestedRpc for Rc<ToolRpc> {
    fn start_nested(
        &self,
        path: &[String],
        input: TypedSchemaValue,
        stdin: Option<ToolStdin>,
        stdout: Option<ToolOutput>,
        stderr: Option<ToolOutput>,
    ) -> NestedCall {
        let rpc = Rc::clone(self);
        let path = path.to_vec();
        let mut call = Box::pin(async move {
            rpc.invoke_and_await(path, input, stdin, stdout, stderr)
                .await
        });
        let state = Rc::new(State::default());
        let started = Rc::clone(&state);
        *state.task.borrow_mut() = Some(spawn_local(async move {
            poll_fn(|cx| {
                let result = call.as_mut().poll(cx);
                if !started.started.replace(true) {
                    started.wake_observers();
                }
                result
            })
            .await
        }));
        let driver = Rc::clone(&state);
        spawn_local(async move {
            let result = poll_fn(|cx| {
                std::pin::Pin::new(driver.task.borrow_mut().as_mut().expect("native task")).poll(cx)
            })
            .await
            .unwrap_or(Err(RpcError::Cancelled("tool invocation cancelled".into())));
            driver.task.borrow_mut().take();
            *driver.terminal.borrow_mut() = Some(result.map(Rc::new).map_err(Rc::new));
            driver.wake_observers();
        });
        NestedCall(state)
    }
}
