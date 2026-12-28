use golem_rust::agentic::OutputStream;
use golem_rust::{ToolError, tool_definition, tool_implementation};
use std::cell::Cell;

#[derive(Debug, Clone, ToolError)]
pub enum LedgerError {
    #[tool_error(kind = "runtime-error", exit_code = 1)]
    Rejected(String),
}

#[tool_definition(version = "1.0.0", mount = "/ledger")]
trait Ledger {
    #[endpoint(post = "/post", mode = "plain", response_headers("X-Ledger" = "posted"))]
    #[arg(diagnostics, channel = "stderr")]
    async fn post(&self, original_name: String, amount: u32, diagnostics: OutputStream) -> String;

    #[endpoint(post = "/close")]
    fn close(&self, reason: String) -> Result<String, LedgerError>;

    #[endpoint(get = "/health")]
    fn health(&self) -> String;

    #[endpoint(head = "/health")]
    fn health_head(&self) -> String;
}

thread_local! {
    static CALLS: Cell<u32> = const { Cell::new(0) };
}

struct LedgerImpl;

#[tool_implementation]
impl Ledger for LedgerImpl {
    async fn post(
        &self,
        original_name: String,
        amount: u32,
        mut diagnostics: OutputStream,
    ) -> String {
        diagnostics
            .write(b"internal ledger diagnostic".to_vec())
            .await
            .unwrap();
        diagnostics.finish().await.unwrap();
        let calls = CALLS.with(|calls| {
            calls.set(calls.get() + 1);
            calls.get()
        });
        format!("{original_name}:{amount}:{calls}")
    }

    fn close(&self, reason: String) -> Result<String, LedgerError> {
        if reason == "trap" {
            panic!("ledger trap");
        }
        if reason == "reject" {
            return Err(LedgerError::Rejected(reason));
        }
        Ok(reason)
    }

    fn health(&self) -> String {
        "healthy".into()
    }

    fn health_head(&self) -> String {
        "healthy".into()
    }
}
