use golem_rust::agentic::{AgentStream, StreamError, spawn_local};
use golem_rust::schema::{FromSchema, IntoSchema};
use golem_rust::{
    FromWire, IntoWire, WireSchema, agent_definition, agent_implementation, endpoint,
};
use std::sync::atomic::{AtomicU64, Ordering};

static INPUT_ITEMS: AtomicU64 = AtomicU64::new(0);
static INPUT_EOF: AtomicU64 = AtomicU64::new(0);
static INPUT_ERRORS: AtomicU64 = AtomicU64::new(0);
// Native transport acceptance can precede durable publication, including a final dropped item.
static OUTPUT_WRITES: AtomicU64 = AtomicU64::new(0);
static OUTPUT_ERRORS: AtomicU64 = AtomicU64::new(0);
static CONTINUATIONS: AtomicU64 = AtomicU64::new(0);
static MARKERS: AtomicU64 = AtomicU64::new(0);
static SSE_INVOCATIONS: AtomicU64 = AtomicU64::new(0);

#[derive(IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub struct EchoOutput {
    pub output: AgentStream<String>,
}

#[derive(IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub struct FramedRecord {
    pub name: String,
    pub number: u32,
}

#[derive(IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub struct SseReport {
    pub model: String,
    pub items: AgentStream<String>,
    pub count: u32,
}

#[agent_definition(serial = true, mount = "/durable-stream-agents/{id}")]
pub trait DurableStreamAgent {
    fn new(id: String) -> Self;

    #[endpoint(get = "/instance")]
    fn instance(&self) -> String;

    #[endpoint(put = "/json/{count}?delay_ms={delay_ms}")]
    fn json(&self, count: u32, delay_ms: u64) -> AgentStream<String>;

    #[endpoint(put = "/bytes/{count}?delay_ms={delay_ms}")]
    fn bytes(&self, count: u32, delay_ms: u64) -> AgentStream<u8>;

    /// Streams `count` items in its `Ok` case, or returns `Err` without a stream when `refuse`.
    fn guarded_json(&self, count: u32, refuse: bool) -> Result<AgentStream<String>, String>;

    #[endpoint(put = "/trapped-output")]
    fn trapped_output(&self, input: AgentStream<String>) -> AgentStream<String>;

    /// Forwards the output of `trapped_output` on a sibling agent, which traps, and reads its own
    /// input until the input ends or fails. The invocation itself completes.
    #[endpoint(put = "/forwarded-trap")]
    async fn forwarded_trap(&self, input: AgentStream<String>) -> AgentStream<String>;

    #[endpoint(put = "/delayed-output/{handle_delay_ms}?delay_ms={delay_ms}")]
    async fn delayed_output(&self, handle_delay_ms: u64, delay_ms: u64) -> AgentStream<String>;

    #[endpoint(put = "/create-output-gate")]
    async fn create_output_gate(&mut self) -> u64;

    #[endpoint(put = "/gated-output")]
    async fn gated_output(&self) -> AgentStream<String>;

    #[endpoint(put = "/echo")]
    fn echo(&self, input: AgentStream<String>) -> EchoOutput;

    #[endpoint(put = "/sink")]
    async fn sink(&self, input: AgentStream<String>) -> String;

    #[endpoint(put = "/sink-pair")]
    async fn sink_pair(&self, left: AgentStream<String>, right: AgentStream<String>)
    -> Vec<String>;

    #[endpoint(put = "/echo-bytes")]
    fn echo_bytes(&self, input: AgentStream<u8>) -> AgentStream<u8>;

    #[endpoint(
        put = "/custom-bytes",
        durable_streams(
            input(
                "input",
                name = "uploads",
                content_type = "application/vnd.golem.events"
            ),
            output(
                "$result",
                name = "events",
                content_type = "application/vnd.golem.events"
            ),
            max_concurrent_readers_per_stream = 1,
        )
    )]
    fn custom_bytes(&self, input: AgentStream<u8>) -> AgentStream<u8>;

    #[endpoint(
        put = "/custom-echo",
        durable_streams(
            input("input", name = "messages"),
            output("$result", name = "responses"),
            max_concurrent_readers_per_stream = 1,
            max_append_requests_per_second_per_stream = 1,
        )
    )]
    #[endpoint(
        put = "/custom-echo-secondary",
        durable_streams(
            input("input", name = "secondary-messages"),
            output("$result", name = "secondary-responses"),
            max_concurrent_readers_per_stream = 16,
            max_append_requests_per_second_per_stream = 2,
        )
    )]
    fn custom_echo(&self, input: AgentStream<String>) -> AgentStream<String>;

    #[endpoint(put = "/echo-records")]
    fn echo_records(&self, input: AgentStream<FramedRecord>) -> AgentStream<FramedRecord>;

    #[endpoint(put = "/prefixed")]
    #[endpoint(put = "/prefixed-query?prefix={prefix}")]
    fn prefixed(&self, input: AgentStream<String>, prefix: String) -> AgentStream<String>;

    #[endpoint(put = "/cancellation-output/{count}?delay_ms={delay_ms}")]
    fn cancellation_output(&self, count: u32, delay_ms: u64) -> AgentStream<String>;

    #[endpoint(put = "/observations")]
    fn observations(&self) -> Vec<u64>;

    #[endpoint(put = "/mark/{value}")]
    fn mark(&self, value: u64) -> u64;

    #[endpoint(put = "/agent-id")]
    fn own_agent_id(&self) -> String;

    #[endpoint(put = "/shadow/{output}")]
    fn shadow(&self, output: String) -> EchoOutput;

    #[endpoint(put = "/bound/{path}?count={count}", headers("x-label" = "label"))]
    fn bound(
        &self,
        message: String,
        count: u32,
        label: String,
        path: String,
    ) -> AgentStream<String>;

    #[endpoint(put = "/isolated-a/{count}")]
    fn isolated_a(&self, count: u32) -> AgentStream<String>;

    #[endpoint(put = "/isolated-b/{count}")]
    fn isolated_b(&self, count: u32) -> AgentStream<String>;

    #[endpoint(get = "/sse-report?count={count}&delay_ms={delay_ms}", mode = "sse")]
    fn sse_report(&self, count: u32, delay_ms: u64) -> SseReport;

    /// Closes its output at once and keeps working for `work_ms`.
    #[endpoint(get = "/sse-working?work_ms={work_ms}", mode = "sse")]
    fn sse_working(&self, work_ms: u64) -> SseReport;

    /// Writes `fail_after` items and then fails its output.
    #[endpoint(get = "/sse-failing?fail_after={fail_after}", mode = "sse")]
    fn sse_failing(&self, fail_after: u32) -> AgentStream<String>;

    /// Like `sse_failing`, with other result fields and a failure of `reason_bytes` bytes.
    #[endpoint(
        get = "/sse-failing-report?fail_after={fail_after}&reason_bytes={reason_bytes}",
        mode = "sse"
    )]
    fn sse_failing_report(&self, fail_after: u32, reason_bytes: u32) -> SseReport;

    #[endpoint(get = "/sse-invocations")]
    fn sse_invocations(&self) -> u64;
}

struct DurableStreamAgentImpl {
    output_gate: Option<golem_rust::PromiseId>,
}

#[agent_implementation]
impl DurableStreamAgent for DurableStreamAgentImpl {
    fn new(_id: String) -> Self {
        Self { output_gate: None }
    }

    fn instance(&self) -> String {
        golem_rust::agentic::get_agent_id().uuid.to_string()
    }

    fn json(&self, count: u32, delay_ms: u64) -> AgentStream<String> {
        stream_with_delay((0..count).map(|i| format!("message-{i:04}")), delay_ms)
    }

    fn guarded_json(&self, count: u32, refuse: bool) -> Result<AgentStream<String>, String> {
        if refuse {
            Err("refused".to_string())
        } else {
            Ok(stream_with_delay(
                (0..count).map(|i| format!("message-{i:04}")),
                0,
            ))
        }
    }

    fn bytes(&self, count: u32, delay_ms: u64) -> AgentStream<u8> {
        stream_with_delay((0..count).map(|i| (i % 251) as u8), delay_ms)
    }

    fn trapped_output(&self, mut input: AgentStream<String>) -> AgentStream<String> {
        let (mut writer, stream) = AgentStream::new();
        spawn_local(async move {
            writer.write_one("before-trap".to_string()).await.unwrap();
            assert_eq!(input.next().await, Some(Ok("trap".to_string())));
            panic!("durable stream producer trap");
        });
        stream
    }

    async fn forwarded_trap(&self, mut input: AgentStream<String>) -> AgentStream<String> {
        let (mut writer, callee_input) = AgentStream::new();
        spawn_local(async move {
            let _ = writer.write_one("trap".to_string()).await;
            let _ = writer.close().await;
        });
        spawn_local(async move { while let Some(Ok(_)) = input.next().await {} });
        let callee = format!("{}-callee", golem_rust::agentic::get_agent_id().uuid);
        DurableStreamAgentClient::upsert(callee)
            .await
            .trapped_output(callee_input)
            .await
    }

    async fn delayed_output(&self, handle_delay_ms: u64, delay_ms: u64) -> AgentStream<String> {
        golem_rust::wasip3::clocks::monotonic_clock::wait_for(
            handle_delay_ms.saturating_mul(1_000_000),
        )
        .await;
        let (mut writer, stream) = AgentStream::new();
        spawn_local(async move {
            // Keep the producer active while testing the reader's wait deadline.
            let mut remaining = delay_ms;
            while remaining > 0 {
                let step = remaining.min(100);
                golem_rust::wasip3::clocks::monotonic_clock::wait_for(step * 1_000_000).await;
                remaining -= step;
            }
            let _ = writer.write_one("delayed-value".to_string()).await;
            let _ = writer.close().await;
        });
        stream
    }

    async fn create_output_gate(&mut self) -> u64 {
        let gate = golem_rust::create_promise().await;
        let index = gate.oplog_idx;
        self.output_gate = Some(gate);
        index
    }

    async fn gated_output(&self) -> AgentStream<String> {
        golem_rust::await_promise(self.output_gate.as_ref().expect("output gate created")).await;
        MARKERS.fetch_add(1, Ordering::Relaxed);
        stream_with_delay(["released".to_string()], 0)
    }

    fn echo(&self, mut input: AgentStream<String>) -> EchoOutput {
        let (mut writer, output) = AgentStream::new();
        spawn_local(async move {
            loop {
                match input.next().await {
                    Some(Ok(value)) => {
                        INPUT_ITEMS.fetch_add(1, Ordering::Relaxed);
                        if writer.write_one(value).await.is_err() {
                            OUTPUT_ERRORS.fetch_add(1, Ordering::Relaxed);
                            break;
                        }
                        OUTPUT_WRITES.fetch_add(1, Ordering::Relaxed);
                    }
                    None => {
                        INPUT_EOF.fetch_add(1, Ordering::Relaxed);
                        let _ = writer.close().await;
                        break;
                    }
                    Some(Err(error)) => {
                        INPUT_ERRORS.fetch_add(1, Ordering::Relaxed);
                        panic!("input stream failed: {error}");
                    }
                }
            }
            CONTINUATIONS.fetch_add(1, Ordering::Relaxed);
        });
        EchoOutput { output }
    }

    async fn sink(&self, mut input: AgentStream<String>) -> String {
        let mut values = Vec::new();
        while let Some(value) = input.next().await {
            values.push(value.expect("sink input failed"));
        }
        values.join("|")
    }

    async fn sink_pair(
        &self,
        mut left: AgentStream<String>,
        mut right: AgentStream<String>,
    ) -> Vec<String> {
        let mut values = Vec::new();
        while let Some(value) = left.next().await {
            values.push(value.expect("left input failed"));
        }
        while let Some(value) = right.next().await {
            values.push(value.expect("right input failed"));
        }
        values
    }

    fn echo_bytes(&self, input: AgentStream<u8>) -> AgentStream<u8> {
        copy_stream(input, |value| value)
    }

    fn custom_bytes(&self, input: AgentStream<u8>) -> AgentStream<u8> {
        copy_stream(input, |value| value)
    }

    fn custom_echo(&self, input: AgentStream<String>) -> AgentStream<String> {
        copy_stream(input, |value| value)
    }

    fn echo_records(&self, input: AgentStream<FramedRecord>) -> AgentStream<FramedRecord> {
        copy_stream(input, |value| value)
    }

    fn prefixed(&self, input: AgentStream<String>, prefix: String) -> AgentStream<String> {
        copy_stream(input, move |value| format!("{prefix}{value}"))
    }

    fn cancellation_output(&self, count: u32, delay_ms: u64) -> AgentStream<String> {
        let (mut writer, output) = AgentStream::new();
        spawn_local(async move {
            for value in 0..count {
                if value != 0 {
                    golem_rust::wasip3::clocks::monotonic_clock::wait_for(
                        delay_ms.saturating_mul(1_000_000),
                    )
                    .await;
                }
                if writer.write_one(format!("cancel-{value}")).await.is_err() {
                    OUTPUT_ERRORS.fetch_add(1, Ordering::Relaxed);
                    break;
                }
                OUTPUT_WRITES.fetch_add(1, Ordering::Relaxed);
            }
            let _ = writer.close().await;
            CONTINUATIONS.fetch_add(1, Ordering::Relaxed);
        });
        output
    }

    fn observations(&self) -> Vec<u64> {
        vec![
            INPUT_ITEMS.load(Ordering::Relaxed),
            INPUT_EOF.load(Ordering::Relaxed),
            OUTPUT_WRITES.load(Ordering::Relaxed),
            OUTPUT_ERRORS.load(Ordering::Relaxed),
            CONTINUATIONS.load(Ordering::Relaxed),
            MARKERS.load(Ordering::Relaxed),
            INPUT_ERRORS.load(Ordering::Relaxed),
        ]
    }

    fn mark(&self, value: u64) -> u64 {
        MARKERS.fetch_add(value, Ordering::Relaxed) + value
    }

    fn own_agent_id(&self) -> String {
        std::env::var("GOLEM_AGENT_ID").unwrap()
    }

    fn shadow(&self, output: String) -> EchoOutput {
        EchoOutput {
            output: stream_with_delay([output], 0),
        }
    }

    fn bound(
        &self,
        message: String,
        count: u32,
        label: String,
        path: String,
    ) -> AgentStream<String> {
        stream_with_delay(
            (0..count).map(|i| format!("{path}|{label}|{i}|{message}")),
            0,
        )
    }

    fn isolated_a(&self, count: u32) -> AgentStream<String> {
        stream_with_delay((0..count).map(|i| format!("a-{i}")), 0)
    }

    fn isolated_b(&self, count: u32) -> AgentStream<String> {
        stream_with_delay((0..count).map(|i| format!("b-{i}")), 0)
    }

    fn sse_report(&self, count: u32, delay_ms: u64) -> SseReport {
        SSE_INVOCATIONS.fetch_add(1, Ordering::Relaxed);
        SseReport {
            model: "reporter".to_string(),
            items: stream_with_delay((1..=count).map(|i| format!("item-{i}")), delay_ms),
            count,
        }
    }

    fn sse_working(&self, work_ms: u64) -> SseReport {
        spawn_local(golem_rust::wasip3::clocks::monotonic_clock::wait_for(
            work_ms.saturating_mul(1_000_000),
        ));
        self.sse_report(1, 0)
    }

    fn sse_failing(&self, fail_after: u32) -> AgentStream<String> {
        SSE_INVOCATIONS.fetch_add(1, Ordering::Relaxed);
        failing_stream(fail_after, "out of paper".to_string())
    }

    fn sse_failing_report(&self, fail_after: u32, reason_bytes: u32) -> SseReport {
        SSE_INVOCATIONS.fetch_add(1, Ordering::Relaxed);
        SseReport {
            model: "reporter".to_string(),
            items: failing_stream(fail_after, "x".repeat(reason_bytes as usize)),
            count: fail_after,
        }
    }

    fn sse_invocations(&self) -> u64 {
        SSE_INVOCATIONS.load(Ordering::Relaxed)
    }
}

fn stream_with_delay<T: IntoWire + FromWire + 'static>(
    values: impl IntoIterator<Item = T>,
    delay_ms: u64,
) -> AgentStream<T> {
    let values = values.into_iter().collect::<Vec<_>>();
    let (mut writer, stream) = AgentStream::new();
    spawn_local(async move {
        for value in values {
            if delay_ms != 0 {
                golem_rust::wasip3::clocks::monotonic_clock::wait_for(
                    delay_ms.saturating_mul(1_000_000),
                )
                .await;
            }
            if writer.write_one(value).await.is_err() {
                break;
            }
        }
        let _ = writer.close().await;
    });
    stream
}

pub(crate) fn copy_stream<T, U>(
    mut input: AgentStream<T>,
    map: impl Fn(T) -> U + 'static,
) -> AgentStream<U>
where
    T: 'static,
    U: IntoWire + FromWire + 'static,
{
    let (mut writer, output) = AgentStream::new();
    spawn_local(async move {
        while let Some(value) = input.next().await {
            let value = match value {
                Ok(value) => value,
                Err(error) => panic!("input stream failed: {error}"),
            };
            if writer.write_one(map(value)).await.is_err() {
                return;
            }
        }
        let _ = writer.close().await;
    });
    output
}

#[agent_definition(mount = "/invalid-durable-stream-agent", serial = true)]
pub trait InvalidDurableStreamAgent {
    fn new() -> Self;

    #[endpoint(
        put = "/text",
        durable_streams(input("input", content_type = "text/plain"))
    )]
    fn text(&self, input: AgentStream<String>) -> AgentStream<String>;
}

struct InvalidDurableStreamAgentImpl;

#[agent_implementation]
impl InvalidDurableStreamAgent for InvalidDurableStreamAgentImpl {
    fn new() -> Self {
        Self
    }

    fn text(&self, input: AgentStream<String>) -> AgentStream<String> {
        input
    }
}

#[agent_definition(ephemeral, mount = "/ephemeral-stream-agents", serial = true)]
pub trait EphemeralStreamAgent {
    fn new() -> Self;

    #[endpoint(get = "/instance")]
    fn instance(&self) -> String;

    #[endpoint(put = "/identity/{label}")]
    fn identity(&self, label: String) -> AgentStream<String>;

    async fn reserve_quota(&self, resource: String);
}

struct EphemeralStreamAgentImpl;

#[agent_implementation]
impl EphemeralStreamAgent for EphemeralStreamAgentImpl {
    fn new() -> Self {
        Self
    }

    fn instance(&self) -> String {
        golem_rust::agentic::get_agent_id().uuid.to_string()
    }

    fn identity(&self, label: String) -> AgentStream<String> {
        stream_with_delay(
            [label, golem_rust::agentic::get_agent_id().uuid.to_string()],
            0,
        )
    }

    async fn reserve_quota(&self, resource: String) {
        let token = golem_rust::quota::QuotaToken::new(&resource, 1);
        token
            .reserve(1)
            .await
            .expect("reserve one unit")
            .commit(1)
            .await;
    }
}

#[agent_definition(mount = "/phantom-stream-agents", phantom_agent = true, serial = true)]
pub trait PhantomStreamAgent {
    fn new() -> Self;

    #[endpoint(get = "/instance")]
    fn instance(&self) -> String;

    #[endpoint(put = "/identity/{label}")]
    fn identity(&self, label: String) -> AgentStream<String>;
}

struct PhantomStreamAgentImpl;

#[agent_implementation]
impl PhantomStreamAgent for PhantomStreamAgentImpl {
    fn new() -> Self {
        Self
    }

    fn instance(&self) -> String {
        golem_rust::agentic::get_agent_id().uuid.to_string()
    }

    fn identity(&self, label: String) -> AgentStream<String> {
        stream_with_delay(
            [label, golem_rust::agentic::get_agent_id().uuid.to_string()],
            0,
        )
    }
}

/// Writes `fail_after` items and then fails with `reason`.
fn failing_stream(fail_after: u32, reason: String) -> AgentStream<String> {
    let (mut writer, output) = AgentStream::new();
    spawn_local(async move {
        for i in 1..=fail_after {
            if writer.write_one(format!("item-{i}")).await.is_err() {
                return;
            }
        }
        // An accepted item can still be unpublished, and a failure would drop it.
        golem_rust::wasip3::clocks::monotonic_clock::wait_for(500_000_000).await;
        let error = golem_rust::schema::try_into_typed_schema_value(&reason)
            .expect("a string has a schema");
        let _ = writer
            .finish(Err(StreamError::Failed(Box::new(error))))
            .await;
    });
    output
}
