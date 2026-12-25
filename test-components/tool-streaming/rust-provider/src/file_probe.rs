//! A tool that runs the file steps of a script.

use super::{ToolRpc, file_steps, wait_at_promise_checkpoint};
use futures_concurrency::prelude::*;
use golem_rust::agentic::IsCancelled;
use golem_rust::{
    FromSchema, IntoSchema, IntoTypedSchemaValue, ToolError, tool_definition, tool_implementation,
};

#[derive(IntoSchema)]
struct Input {
    script: String,
}

#[derive(Debug, Clone, ToolError)]
pub enum FileProbeError {
    #[tool_error(kind = "runtime-error", exit_code = 130)]
    Cancelled,
}

impl IsCancelled for FileProbeError {
    fn is_cancelled(&self) -> bool {
        true
    }
}

#[tool_definition(version = "1.0.0")]
pub trait FileProbe {
    /// Runs the steps of the script, and stops at the current one when the call is cancelled.
    async fn run(
        &self,
        script: String,
        context: golem_rust::agentic::InvocationContext,
    ) -> Result<String, FileProbeError>;
}

struct FileProbeImpl;

#[tool_implementation]
impl FileProbe for FileProbeImpl {
    async fn run(
        &self,
        script: String,
        context: golem_rust::agentic::InvocationContext,
    ) -> Result<String, FileProbeError> {
        let steps = async { Ok(file_steps::run(&script, wait_at_promise_checkpoint, call).await) };
        let cancelled = async {
            context.signal().cancelled().await;
            Err(FileProbeError::Cancelled)
        };
        (steps, cancelled).race().await
    }
}

/// Runs `script` in a new call of the tool.
async fn call(script: String) -> String {
    let input = Input { script }
        .into_typed_schema_value()
        .expect("encode the file probe input");
    let input = golem_rust::encode_typed_schema_value(&input).expect("encode the wire input");
    let result = ToolRpc::create("file-probe")
        .expect("the file probe is bound")
        .invoke_and_await(vec!["run".to_string()], input, None, None, None)
        .await;
    match result {
        Ok(result) => {
            let value = golem_rust::decode_typed_schema_value_owned(
                result.result.expect("the file probe returns a result"),
            )
            .expect("decode the file probe result");
            String::from_value(value.value()).expect("the file probe result is a string")
        }
        Err(error) => format!("failed:{error:?}"),
    }
}
