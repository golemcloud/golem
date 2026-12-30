//! An agent that runs file steps itself and in calls of the tool `file-probe`.

use super::{NestedRpc, ToolRpc, wait_at_promise_checkpoint};
use futures_concurrency::prelude::*;
use golem_rust::schema::wit::wire::RpcError;
use golem_rust::{
    FromSchema, IntoSchema, IntoTypedSchemaValue, agent_definition, agent_implementation,
    decode_typed_schema_value_owned,
};
use std::rc::Rc;

#[path = "../../rust-provider/src/file_steps.rs"]
mod file_steps;

#[derive(IntoSchema)]
struct Input {
    script: String,
}

#[agent_definition(snapshotting = "enabled")]
pub trait FileProbeCaller {
    fn new(name: String) -> Self;

    /// Runs the steps in the agent. A `nest` step runs its script in the tool.
    async fn run_here(&self, script: String) -> String;
    /// Runs each script in its own call of the tool, all at once.
    async fn run_in_tools(&self, scripts: Vec<String>) -> Vec<String>;
    /// Runs the script in the tool, and cancels the call when the checkpoint `cancel` completes.
    async fn cancel_tool(&self, script: String) -> String;
    /// Starts the script in the tool, and returns while the tool runs.
    async fn detach_tool(&self, script: String);
}

struct FileProbeCallerImpl;

#[agent_implementation]
impl FileProbeCaller for FileProbeCallerImpl {
    fn new(_name: String) -> Self {
        Self
    }

    async fn run_here(&self, script: String) -> String {
        file_steps::run(&script, wait_at_promise_checkpoint, async |script| {
            finish(start(script)).await
        })
        .await
    }

    async fn run_in_tools(&self, scripts: Vec<String>) -> Vec<String> {
        scripts
            .into_iter()
            .map(|script| async { finish(start(script)).await })
            .collect::<Vec<_>>()
            .join()
            .await
    }

    async fn cancel_tool(&self, script: String) -> String {
        let call = start(script);
        wait_at_promise_checkpoint("cancel").await;
        call.cancel();
        finish(call).await
    }

    async fn detach_tool(&self, script: String) {
        start(script).started().await;
    }

    async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
        Ok(Vec::new())
    }

    async fn load_snapshot(
        _bytes: Vec<u8>,
        _context: golem_rust::agentic::SnapshotRestoreContext,
    ) -> Result<Self, String> {
        Ok(Self)
    }
}

fn start(script: String) -> super::NestedCall {
    let input = Input { script }
        .into_typed_schema_value()
        .expect("encode the file probe input");
    let input = golem_rust::encode_typed_schema_value(&input).expect("encode the wire input");
    ToolRpc::create("file-probe")
        .expect("the file probe is bound")
        .start_nested(&["run".to_string()], input, None, None, None)
}

async fn finish(call: super::NestedCall) -> String {
    match call.observe().await {
        Ok(result) => {
            drop(call);
            let result = Rc::into_inner(result)
                .and_then(|result| result.result)
                .expect("the file probe returns a result");
            let value = decode_typed_schema_value_owned(result).expect("decode the result");
            String::from_value(value.value()).expect("the file probe result is a string")
        }
        Err(error) => match &*error {
            RpcError::Cancelled(_) => "cancelled".to_string(),
            _ => "failed".to_string(),
        },
    }
}
