//! A call tree for `golem invocation trace`: a chat invocation awaits a billing invocation,
//! which calls the `streaming` tool and schedules a receipt invocation.

use golem_rust::bindings::golem::agent::host::Datetime;
use golem_rust::{agent_definition, agent_implementation};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use streaming_tool_guest_client::StreamingClient;

#[agent_definition(serial = true)]
pub trait TraceChat {
    fn new(name: String) -> Self;
    async fn ask(&self, billing: String, receipt: String) -> String;
}

struct TraceChatImpl;

#[agent_implementation]
impl TraceChat for TraceChatImpl {
    fn new(_name: String) -> Self {
        Self
    }

    async fn ask(&self, billing: String, receipt: String) -> String {
        TraceBillingClient::upsert(billing)
            .await
            .charge(receipt)
            .await
    }
}

#[agent_definition(serial = true)]
pub trait TraceBilling {
    fn new(name: String) -> Self;
    async fn charge(&self, receipt: String) -> String;
}

struct TraceBillingImpl;

#[agent_implementation]
impl TraceBilling for TraceBillingImpl {
    fn new(_name: String) -> Self {
        Self
    }

    async fn charge(&self, receipt: String) -> String {
        let charged = StreamingClient::default()
            .no_stream("charge".to_string())
            .await
            .expect("call the streaming tool");
        let at = SystemTime::now().duration_since(UNIX_EPOCH).unwrap() + Duration::from_millis(200);
        TraceReceiptClient::upsert(receipt)
            .await
            .schedule_send(
                charged.clone(),
                Datetime {
                    seconds: at.as_secs() as i64,
                    nanoseconds: at.subsec_nanos(),
                },
            )
            .await
            .expect("schedule the receipt");
        charged
    }
}

#[agent_definition(serial = true)]
pub trait TraceReceipt {
    fn new(name: String) -> Self;
    fn send(&self, text: String) -> String;
}

struct TraceReceiptImpl;

#[agent_implementation]
impl TraceReceipt for TraceReceiptImpl {
    fn new(_name: String) -> Self {
        Self
    }

    fn send(&self, text: String) -> String {
        text
    }
}
