//! An agent that is not serial and keeps an RPC client, a span and an invocation context that one
//! invocation creates while another runs, for the runtime image tests.

use golem_rust::bindings::golem::agent::host::WasmRpc;
use golem_rust::bindings::golem::api::context::{
    AttributeValue, InvocationContext, Span, current_context, start_span,
};
use golem_rust::{
    PromiseId, SchemaValue, agent_definition, agent_implementation, await_promise, create_promise,
};
use std::cell::RefCell;

fn error(error: impl std::fmt::Debug) -> String {
    format!("{error:?}")
}

fn no_parameters() -> Result<golem_rust::schema::wit::wire::SchemaValueTree, String> {
    golem_rust::encode_schema_value(&SchemaValue::Record { fields: vec![] }).map_err(error)
}

// The agent keeps an RPC client, and only a runtime image holds it.
#[agent_definition(
    serial = false,
    snapshotting = "enabled",
    snapshot_kind = "runtime-image"
)]
pub trait OverlappingResources {
    fn new(name: String) -> Self;

    /// Creates a promise that `wait_for_release` waits for.
    async fn create_release(&self) -> PromiseId;
    /// Waits until `release` completes.
    async fn wait_for_release(&self, release: PromiseId);
    /// Keeps an RPC client of the `HeldResources` agent `peer` and calls `bump` on it once, and
    /// keeps an open span and the invocation context that it is the current span of.
    async fn hold(&self, peer: String) -> Result<(), String>;
    /// Calls `bump` on the peer through the kept RPC client, sets the attribute `used` on the kept
    /// span, and gives the `used` attribute that the kept invocation context reads then.
    async fn use_held(&self) -> Result<Option<String>, String>;
}

struct Held {
    rpc: WasmRpc,
    span: Span,
    context: InvocationContext,
}

pub struct OverlappingResourcesImpl {
    held: RefCell<Option<Held>>,
}

#[agent_implementation]
impl OverlappingResources for OverlappingResourcesImpl {
    fn new(_name: String) -> Self {
        Self {
            held: RefCell::new(None),
        }
    }

    async fn create_release(&self) -> PromiseId {
        create_promise().await
    }

    async fn wait_for_release(&self, release: PromiseId) {
        await_promise(&release).await;
    }

    async fn hold(&self, peer: String) -> Result<(), String> {
        let span = start_span("held");
        let context = current_context();
        let rpc = WasmRpc::upsert(
            "HeldResources".to_string(),
            golem_rust::encode_schema_value(&SchemaValue::Record {
                fields: vec![SchemaValue::String(peer)],
            })
            .map_err(error)?,
        )
        .await
        .map_err(error)?;
        rpc.invoke_and_await("bump".to_string(), no_parameters()?, None)
            .await
            .map_err(error)?;
        *self.held.borrow_mut() = Some(Held { rpc, span, context });
        Ok(())
    }

    async fn use_held(&self) -> Result<Option<String>, String> {
        // The resources leave the cell during the call, so no borrow lasts across the await.
        let held = self
            .held
            .borrow_mut()
            .take()
            .ok_or("the agent keeps no resources")?;
        let called = held
            .rpc
            .invoke_and_await("bump".to_string(), no_parameters()?, None)
            .await
            .map_err(error);
        held.span
            .set_attribute("used", &AttributeValue::String("yes".to_string()));
        let used = held
            .context
            .get_attribute("used", true)
            .map(|AttributeValue::String(value)| value);
        *self.held.borrow_mut() = Some(held);
        called.map(|_| used)
    }
}
