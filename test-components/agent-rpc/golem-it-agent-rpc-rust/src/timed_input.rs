//! Calls whose input stream the caller writes with a timer before each item, so the caller's
//! history interleaves the items with completions that only its own replay can consume.
use golem_rust::agentic::{AgentStream, spawn_local};
use golem_rust::wasip3::clocks::monotonic_clock::wait_for;
use golem_rust::{PromiseId, agent_definition, agent_implementation, await_promise};
use std::cell::RefCell;
use std::future::{Future, poll_fn};
use std::pin::pin;

const PAUSE_NANOS: u64 = 20_000_000;
/// Longer than any test runs.
const OPEN_INPUT_NANOS: u64 = 3_600_000_000_000;

/// Reads whole input streams and holds its result until a gate opens.
#[agent_definition(serial = true)]
pub trait TimedInputReader {
    fn new(name: String) -> Self;
    async fn create_gate(&self) -> PromiseId;
    async fn pass_gate(&self, gate: PromiseId);
    async fn read(&self, input: AgentStream<u32>, gate: PromiseId) -> Vec<u32>;
    /// The first two items. Reads the rest in the background.
    async fn read_two_items(&self, input: AgentStream<u32>) -> Vec<u32>;
    async fn read_bytes(&self, input: AgentStream<u8>, gate: PromiseId) -> Vec<u8>;
    async fn read_two(
        &self,
        first: AgentStream<u32>,
        second: AgentStream<u32>,
        gate: PromiseId,
    ) -> Vec<Vec<u32>>;
    fn numbers(&self) -> AgentStream<u32>;
    /// Every input that `read` read to its end so far.
    fn inputs(&self) -> Vec<Vec<u32>>;
}

struct TimedInputReaderImpl {
    _name: String,
    inputs: RefCell<Vec<Vec<u32>>>,
}

#[agent_implementation]
impl TimedInputReader for TimedInputReaderImpl {
    fn new(name: String) -> Self {
        Self {
            _name: name,
            inputs: RefCell::default(),
        }
    }

    async fn create_gate(&self) -> PromiseId {
        golem_rust::create_promise().await
    }

    async fn pass_gate(&self, gate: PromiseId) {
        await_promise(&gate).await;
    }

    async fn read(&self, input: AgentStream<u32>, gate: PromiseId) -> Vec<u32> {
        let items = input.collect().await.expect("read the input");
        self.inputs.borrow_mut().push(items.clone());
        await_promise(&gate).await;
        items
    }

    async fn read_two_items(&self, mut input: AgentStream<u32>) -> Vec<u32> {
        let mut items = Vec::new();
        while items.len() < 2 {
            let item = input.next().await.expect("an open input");
            items.push(item.expect("read an item"));
        }
        spawn_local(async move {
            let _ = input.collect().await;
        });
        items
    }

    async fn read_bytes(&self, input: AgentStream<u8>, gate: PromiseId) -> Vec<u8> {
        let bytes = input.collect().await.expect("read the byte input");
        await_promise(&gate).await;
        bytes
    }

    async fn read_two(
        &self,
        first: AgentStream<u32>,
        second: AgentStream<u32>,
        gate: PromiseId,
    ) -> Vec<Vec<u32>> {
        let first = first.collect().await.expect("read the first input");
        let second = second.collect().await.expect("read the second input");
        await_promise(&gate).await;
        vec![first, second]
    }

    fn numbers(&self) -> AgentStream<u32> {
        let (mut writer, stream) = AgentStream::new();
        spawn_local(async move {
            let _ = writer.write_all(vec![401, 23]).await;
            let _ = writer.close().await;
        });
        stream
    }

    fn inputs(&self) -> Vec<Vec<u32>> {
        self.inputs.borrow().clone()
    }
}

/// As `TimedInputReader::read`, on an instance of its own. `holder` awaits the gate for it.
#[agent_definition(mode = "ephemeral", serial = true)]
pub trait EphemeralTimedInputReader {
    fn new(name: String) -> Self;
    async fn read(&self, input: AgentStream<u32>, holder: String, gate: PromiseId) -> Vec<u32>;
}

struct EphemeralTimedInputReaderImpl {
    _name: String,
}

#[agent_implementation]
impl EphemeralTimedInputReader for EphemeralTimedInputReaderImpl {
    fn new(name: String) -> Self {
        Self { _name: name }
    }

    async fn read(&self, input: AgentStream<u32>, holder: String, gate: PromiseId) -> Vec<u32> {
        let items = input.collect().await.expect("read the input");
        TimedInputReaderClient::upsert(holder)
            .await
            .pass_gate(gate)
            .await;
        items
    }
}

/// Writes 31, 7 and 202 with a timer before each, and with a `pause` before the last.
fn timed_items(pause: Option<PromiseId>) -> AgentStream<u32> {
    let (mut writer, stream) = AgentStream::new();
    spawn_local(async move {
        for item in [31, 7] {
            wait_for(PAUSE_NANOS).await;
            writer.write_one(item).await.expect("write an item");
        }
        if let Some(pause) = pause {
            await_promise(&pause).await;
        }
        wait_for(PAUSE_NANOS).await;
        writer.write_one(202).await.expect("write the last item");
        writer.close().await.expect("close the input");
    });
    stream
}

/// Calls the readers of the same name with timed input.
#[agent_definition(serial = true)]
pub trait TimedInputSender {
    fn new(name: String) -> Self;
    async fn create_gate(&self) -> PromiseId;
    /// The result of `read`. Awaits `pause` before the last item, and `after` once the call
    /// returned.
    async fn send(
        &self,
        reader_gate: PromiseId,
        pause: Option<PromiseId>,
        after: Option<PromiseId>,
    ) -> Vec<u32>;
    /// The result of `read_two_items`, whose input stays open. Awaits `after` once the call
    /// returned.
    async fn send_beyond_result(&self, after: Option<PromiseId>) -> Vec<u32>;
    /// As `send`, to a new ephemeral reader.
    async fn send_to_ephemeral(&self, reader_gate: PromiseId, after: Option<PromiseId>)
    -> Vec<u32>;
    /// Writes two items, or as many as the input takes, and leaves the input open. Drops the call
    /// when `drop_call` completes, and then awaits `after`.
    async fn send_and_drop(
        &self,
        ephemeral: bool,
        reader_gate: PromiseId,
        drop_call: PromiseId,
        after: PromiseId,
    );
    async fn send_bytes(&self, reader_gate: PromiseId) -> Vec<u8>;
    /// Sends a stream of the reader back to it, beside a timed one.
    async fn send_forwarded_and_timed(&self, reader_gate: PromiseId) -> Vec<Vec<u32>>;
}

struct TimedInputSenderImpl {
    name: String,
}

#[agent_implementation]
impl TimedInputSender for TimedInputSenderImpl {
    fn new(name: String) -> Self {
        Self { name }
    }

    async fn create_gate(&self) -> PromiseId {
        golem_rust::create_promise().await
    }

    async fn send(
        &self,
        reader_gate: PromiseId,
        pause: Option<PromiseId>,
        after: Option<PromiseId>,
    ) -> Vec<u32> {
        let items = TimedInputReaderClient::upsert(self.name.clone())
            .await
            .read(timed_items(pause), reader_gate)
            .await;
        if let Some(after) = after {
            await_promise(&after).await;
        }
        items
    }

    async fn send_beyond_result(&self, after: Option<PromiseId>) -> Vec<u32> {
        let (mut writer, input) = AgentStream::new();
        spawn_local(async move {
            for item in [31u32, 7] {
                wait_for(PAUSE_NANOS).await;
                writer.write_one(item).await.expect("write an item");
            }
            // A fork cannot await a promise of its source.
            wait_for(OPEN_INPUT_NANOS).await;
            drop(writer);
        });
        let items = TimedInputReaderClient::upsert(self.name.clone())
            .await
            .read_two_items(input)
            .await;
        if let Some(after) = after {
            await_promise(&after).await;
        }
        items
    }

    async fn send_to_ephemeral(
        &self,
        reader_gate: PromiseId,
        after: Option<PromiseId>,
    ) -> Vec<u32> {
        let items = EphemeralTimedInputReaderClient::upsert(self.name.clone())
            .await
            .read(timed_items(None), self.name.clone(), reader_gate)
            .await
            .value;
        if let Some(after) = after {
            await_promise(&after).await;
        }
        items
    }

    async fn send_and_drop(
        &self,
        ephemeral: bool,
        reader_gate: PromiseId,
        drop_call: PromiseId,
        after: PromiseId,
    ) {
        let (mut writer, input) = AgentStream::new();
        spawn_local({
            let after = after.clone();
            async move {
                for item in [31u32, 7] {
                    wait_for(PAUSE_NANOS).await;
                    if writer.write_one(item).await.is_err() {
                        break;
                    }
                }
                await_promise(&after).await;
            }
        });
        if ephemeral {
            let reader = EphemeralTimedInputReaderClient::upsert(self.name.clone()).await;
            let call = reader.read(input, self.name.clone(), reader_gate);
            drop_when(call, await_promise(&drop_call)).await;
        } else {
            let reader = TimedInputReaderClient::upsert(self.name.clone()).await;
            drop_when(reader.read(input, reader_gate), await_promise(&drop_call)).await;
        }
        await_promise(&after).await;
    }

    async fn send_bytes(&self, reader_gate: PromiseId) -> Vec<u8> {
        let (mut writer, input) = AgentStream::<u8>::new();
        spawn_local(async move {
            for bytes in [vec![31, 7], vec![202]] {
                wait_for(PAUSE_NANOS).await;
                writer.write_all(bytes).await.expect("write the bytes");
            }
            wait_for(PAUSE_NANOS).await;
            writer.close().await.expect("close the byte input");
        });
        TimedInputReaderClient::upsert(self.name.clone())
            .await
            .read_bytes(input, reader_gate)
            .await
    }

    async fn send_forwarded_and_timed(&self, reader_gate: PromiseId) -> Vec<Vec<u32>> {
        let numbers = TimedInputReaderClient::upsert(format!("{}-numbers", self.name))
            .await
            .numbers()
            .await;
        TimedInputReaderClient::upsert(self.name.clone())
            .await
            .read_two(numbers, timed_items(None), reader_gate)
            .await
    }
}

/// Runs `call` until `stop` ends, and drops it. The call must not end first.
async fn drop_when<T, S>(call: impl Future<Output = T>, stop: impl Future<Output = S>) {
    let mut call = pin!(call);
    let mut stop = pin!(stop);
    poll_fn(|cx| {
        assert!(call.as_mut().poll(cx).is_pending(), "the call ended early");
        stop.as_mut().poll(cx).map(|_| ())
    })
    .await
}
