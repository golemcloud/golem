//! Agents whose invocations keep state on the stack, on the heap and in the agent value while
//! they wait, for the tests of runtime images that are taken while invocations run.

use crate::raw_wasi_http::read_body;
use crate::snapshot_card_recovery::{
    self,
    raw::{derive_scope_card, id, labelled_wallet},
};
use futures_concurrency::prelude::*;
use golem_rust::agentic::{AgentStream, Cancelled, spawn_local};
use golem_rust::bindings::golem::agent::invocation_context::cancel_requested;
use golem_rust::bindings::golem::rdbms::postgres::{
    DbConnection as PgConnection, DbResultStream as PgStream, DbRow as PgRow, DbValue as PgValue,
    Error as PgError, LazyDbValue as PgLazyValue,
};
use golem_rust::durability::{Durability, DurableFunctionType};
use golem_rust::golem_schema::CardId;
use golem_rust::schema::wit::direct;
use golem_rust::schema::{FromSchema, StreamError};
use golem_rust::wasip3::http::{client, types};
use golem_rust::wasip3::sockets::types::{
    ErrorCode as SocketError, IpAddressFamily, IpSocketAddress, Ipv4SocketAddress, TcpSocket,
};
use golem_rust::wasip3::wit_bindgen::{FutureReader, StreamReader, StreamResult};
use golem_rust::wasip3::{wit_future, wit_stream};
use golem_rust::websocket::{WebSocketError, WebSocketReconstructionPolicy};
use golem_rust::{
    PromiseId, WebSocketMessage, WebsocketConnection, agent_definition, agent_implementation,
    await_promise, create_promise, oplog_commit,
};
use std::cell::{Cell, RefCell};
use std::pin::pin;
use std::rc::Rc;
use std::task::{Poll, Waker};

const HEAP_WORDS: usize = 1 << 17;

fn random() -> u64 {
    wasi::random::random::get_random_u64()
}

async fn nap(millis: u64) -> u64 {
    golem_rust::wasip3::clocks::monotonic_clock::wait_for(millis * 1_000_000).await;
    millis
}

async fn request(tag: &str) -> String {
    let port = std::env::var("PORT").expect("Requires a PORT env var set");
    let response = wasi_fetch::Client::new()
        .get(&format!("http://localhost:{port}/{tag}"))
        .send()
        .await
        .unwrap();
    response.into_body().text().await.unwrap()
}

/// A heap that `rounds` rounds of pure computation fill.
fn computed_heap(rounds: u64) -> Vec<u64> {
    let mut heap = vec![1u64; HEAP_WORDS];
    for round in 0..rounds {
        for (index, value) in heap.iter_mut().enumerate() {
            *value =
                value.wrapping_mul(6364136223846793005).rotate_left(17) ^ (index as u64 + round);
        }
    }
    heap
}

/// A `GET` request without trailers, and the future of its transmission. The trailers future gives
/// an error with `failed_trailers`.
fn get_request(
    path: &str,
    scheme: types::Scheme,
    contents: Option<StreamReader<u8>>,
    failed_trailers: bool,
) -> (types::Request, FutureReader<Result<(), types::ErrorCode>>) {
    let port = std::env::var("PORT").expect("Requires a PORT env var set");
    let (trailers, trailers_reader) =
        wit_future::new::<Result<Option<types::Fields>, types::ErrorCode>>(if failed_trailers {
            || Err(types::ErrorCode::HttpProtocolError)
        } else {
            || Ok(None)
        });
    let (request, transmitted) =
        types::Request::new(types::Fields::new(), contents, trailers_reader, None);
    drop(trailers);
    request
        .set_path_with_query(Some(&format!("/{path}")))
        .unwrap();
    request.set_scheme(Some(&scheme)).unwrap();
    request
        .set_authority(Some(&format!("localhost:{port}")))
        .unwrap();
    (request, transmitted)
}

/// Sends a request without a body. Gives its response unread, and the future of its transmission.
async fn get(path: &str) -> (types::Response, FutureReader<Result<(), types::ErrorCode>>) {
    let (request, transmitted) = get_request(path, types::Scheme::Http, None, false);
    (client::send(request).await.unwrap(), transmitted)
}

/// Depends on every byte and its position.
fn body_checksum(body: &[u8]) -> u64 {
    body.iter().fold(0, |sum: u64, byte| {
        sum.wrapping_mul(1_099_511_628_211)
            .wrapping_add(u64::from(*byte) + 1)
    })
}

fn checksum(heap: &[u64]) -> u64 {
    heap.iter()
        .fold(0, |sum: u64, value| sum.rotate_left(1) ^ value)
}

/// A serial agent whose invocation waits for timers.
#[agent_definition(snapshotting = "enabled", snapshot_kind = "runtime-image")]
pub trait SerialSleeper {
    fn new(name: String) -> Self;
    /// Fills a heap in `rounds` rounds and sends a request. Then waits `naps` times for two timers
    /// at once, of `millis` and `2 * millis`, and sends a request after each pair.
    async fn run(&mut self, rounds: u64, millis: u64, naps: u32) -> String;
    /// The results of `run` so far.
    fn finished(&self) -> Vec<String>;
}

struct SerialSleeperImpl {
    finished: Vec<String>,
}

#[agent_implementation]
impl SerialSleeper for SerialSleeperImpl {
    fn new(_name: String) -> Self {
        Self {
            finished: Vec::new(),
        }
    }

    async fn run(&mut self, rounds: u64, millis: u64, naps: u32) -> String {
        let first = random();
        let heap = computed_heap(rounds);
        let mut steps = vec![request("before").await];
        for index in 0..naps {
            let woken = (nap(millis), nap(2 * millis)).join().await;
            steps.push(format!(
                "{woken:?}{}",
                request(&format!("after-{index}")).await
            ));
        }
        let result = format!(
            "{first:x} {:x} {} {:x}",
            checksum(&heap),
            steps.join(";"),
            random()
        );
        self.finished.push(result.clone());
        result
    }

    fn finished(&self) -> Vec<String> {
        self.finished.clone()
    }
}

/// Waits for the promises of `gates` that are for the item `index`.
async fn pass_gates(gates: &[(u32, PromiseId)], index: u32) {
    for (item, gate) in gates {
        if *item == index {
            await_promise(gate).await;
        }
    }
}

/// Starts to write the stream that `answers` of the walkers describes, with the checksum of `heap`.
fn write_answers(
    heap: Vec<u64>,
    tag: String,
    count: u32,
    millis: u64,
    failure: Option<String>,
    gates: Vec<(u32, PromiseId)>,
    log: Rc<RefCell<Vec<String>>>,
) -> AgentStream<String> {
    let (mut writer, answers) = AgentStream::new();
    spawn_local(async move {
        let mut taken = 0;
        for index in 0..count {
            pass_gates(&gates, index).await;
            nap(millis).await;
            let answer = request(&format!("{tag}-{index}")).await;
            if writer.write_one(answer).await.is_err() {
                break;
            }
            taken += 1;
        }
        let sum = format!("{:x}", checksum(&heap));
        if taken == count && writer.write_one(sum).await.is_ok() {
            taken += 1;
            let outcome = failure.map_or(Ok(()), |failure| Err(failure.into()));
            writer.finish(outcome).await.unwrap();
        }
        log.borrow_mut().push(format!("{tag} {taken}"));
    });
    answers
}

/// The items of the stream, and the error that it ends with, if there is one.
async fn read_answers(mut answers: AgentStream<String>) -> String {
    let mut read = Vec::new();
    while let Some(answer) = answers.next().await {
        read.push(match answer {
            Ok(answer) => answer,
            Err(StreamError::Failed(error)) => {
                format!("failed: {}", String::from_value(error.value()).unwrap())
            }
            Err(error) => panic!("{error}"),
        });
    }
    read.join(";")
}

/// A stream of `item-0` to `item-<count - 1>`, with a timer of `millis` before each. An item
/// also waits for the promises that `gates` has with its index.
fn slow_items(count: u32, millis: u64, gates: Vec<(u32, PromiseId)>) -> AgentStream<String> {
    let (mut writer, items) = AgentStream::new();
    spawn_local(async move {
        for index in 0..count {
            pass_gates(&gates, index).await;
            nap(millis).await;
            writer.write_one(format!("item-{index}")).await.unwrap();
        }
        writer.close().await.unwrap();
    });
    items
}

/// Reads the items and sends a request for each, and gives `observe` the answer. Then waits for a
/// timer of `millis` with the outcome of the stream unread.
async fn read_with_requests(
    prefix: &str,
    items: AgentStream<String>,
    millis: u64,
    observe: impl Fn(&str),
) -> String {
    let (mut items, outcome) = items.into_raw().await.unwrap();
    let mut answers = Vec::new();
    while let Some(item) = items.next().await {
        let item: String = direct::decode(item).unwrap();
        let answer = request(&format!("{prefix}{item}")).await;
        observe(&answer);
        answers.push(answer);
    }
    nap(millis).await;
    outcome.await.expect("the stream ends without an error");
    answers.join(";")
}

/// Starts background work with a heap: `naps` steps with a timer of `millis` and a request with the
/// `tag`. Then it adds the checksum of the heap and the answers to `finished`. Gives the checksum.
fn work_in_background(
    tag: String,
    millis: u64,
    naps: u32,
    finished: Rc<RefCell<Vec<String>>>,
) -> String {
    let heap = computed_heap(1);
    let sum = format!("{:x}", checksum(&heap));
    spawn_local(async move {
        let mut answers = Vec::new();
        for index in 0..naps {
            nap(millis).await;
            answers.push(request(&format!("{tag}-{index}")).await);
        }
        let result = format!("{:x} {}", checksum(&heap), answers.join(";"));
        finished.borrow_mut().push(result);
    });
    sum
}

/// An agent whose overlapping invocations share the agent value.
#[agent_definition(
    snapshotting = "enabled",
    snapshot_kind = "runtime-image",
    serial = false
)]
pub trait OverlappingWalkers {
    fn new(name: String) -> Self;
    /// Creates a promise that only this agent can await.
    async fn create_gate(&self) -> PromiseId;
    /// Fills a heap in `rounds` rounds, then takes `naps` steps: a timer of `millis` and a
    /// request. Each answer also goes to the shared log.
    async fn walk(&self, tag: String, rounds: u64, millis: u64, naps: u32) -> String;
    /// Sends requests to `path` until a walk finished, each as soon as it has the answer to the one
    /// before, and gives their count.
    async fn requests_until_a_walk_finished(&self, path: String) -> u32;
    /// Waits, without a host call of its own, until `count` walks finished, and gives the log.
    async fn walks_finished(&self, count: u32) -> Vec<String>;
    /// Gives a stream of `count` items, with a timer of `millis` before each. An item also waits
    /// for the promises of this agent that `gates` has with its index.
    fn items(&self, count: u32, millis: u64, gates: Vec<(u32, PromiseId)>) -> AgentStream<String>;
    /// Calls `read_items` of the waiter `target` with such a stream, and gives its result.
    async fn send_items(
        &self,
        target: String,
        count: u32,
        millis: u64,
        gates: Vec<(u32, PromiseId)>,
    ) -> String;
    /// Calls `read_groups` of the waiter `target` with two groups of two items and three other
    /// items. The second group and the items after the first one of each stream wait for the
    /// promise `gate` of this agent. Gives its result.
    async fn send_groups(&self, target: String, millis: u64, gate: PromiseId) -> String;
    /// Fills a heap, reads the `items` of the walkers `target` and sends a request with the `tag`
    /// for each. Each answer also goes to the shared log. The `gates` are promises of the target.
    async fn read_items_of(
        &self,
        tag: String,
        target: String,
        count: u32,
        millis: u64,
        gates: Vec<(u32, PromiseId)>,
    ) -> String;
    /// Gives a result at once, and goes on with `work_in_background`, which adds to the shared log.
    async fn return_then_walk(&self, tag: String, millis: u64, naps: u32) -> String;
    /// Gives a stream of the answers to `count` requests with the `tag`, with a timer of `millis`
    /// before each, and then the checksum of a heap that the writing task keeps. The stream ends
    /// with the error `failure`, if there is one. When the writing task ends, the count of the
    /// items that the reader took goes to the shared log. An answer also waits for the promises of
    /// this agent that `gates` has with its index.
    fn answers(
        &self,
        tag: String,
        count: u32,
        millis: u64,
        failure: Option<String>,
        gates: Vec<(u32, PromiseId)>,
    ) -> AgentStream<String>;
    /// Gives a stream of `count` groups of the bytes `3 * n`, `3 * n + 1` and `3 * n + 2`, with a
    /// timer of `millis` before each, and then the little-endian checksum of such a heap.
    fn bytes(&self, count: u8, millis: u64) -> AgentStream<u8>;
    /// The shared log.
    fn log(&self) -> Vec<String>;
}

struct OverlappingWalkersImpl {
    log: Rc<RefCell<Vec<String>>>,
    walks: Cell<u32>,
    waiting: RefCell<Vec<Waker>>,
}

#[agent_implementation]
impl OverlappingWalkers for OverlappingWalkersImpl {
    fn new(_name: String) -> Self {
        Self {
            log: Rc::default(),
            walks: Cell::default(),
            waiting: RefCell::default(),
        }
    }

    async fn create_gate(&self) -> PromiseId {
        create_promise().await
    }

    async fn walk(&self, tag: String, rounds: u64, millis: u64, naps: u32) -> String {
        let first = random();
        let heap = computed_heap(rounds);
        let mut steps = Vec::new();
        for index in 0..naps {
            nap(millis).await;
            let answer = request(&format!("{tag}-{index}")).await;
            self.log.borrow_mut().push(answer.clone());
            steps.push(answer);
        }
        self.walks.set(self.walks.get() + 1);
        for waker in self.waiting.take() {
            waker.wake();
        }
        format!("{first:x} {:x} {}", checksum(&heap), steps.join(";"))
    }

    async fn requests_until_a_walk_finished(&self, path: String) -> u32 {
        let mut count = 0;
        while self.walks.get() == 0 {
            request(&path).await;
            count += 1;
        }
        count
    }

    async fn walks_finished(&self, count: u32) -> Vec<String> {
        std::future::poll_fn(|cx| {
            if self.walks.get() >= count {
                return Poll::Ready(());
            }
            self.waiting.borrow_mut().push(cx.waker().clone());
            Poll::Pending
        })
        .await;
        self.log.borrow().clone()
    }

    fn items(&self, count: u32, millis: u64, gates: Vec<(u32, PromiseId)>) -> AgentStream<String> {
        slow_items(count, millis, gates)
    }

    async fn send_items(
        &self,
        target: String,
        count: u32,
        millis: u64,
        gates: Vec<(u32, PromiseId)>,
    ) -> String {
        SerialWaiterClient::upsert(target)
            .await
            .read_items(slow_items(count, millis, gates), millis)
            .await
    }

    async fn send_groups(&self, target: String, millis: u64, gate: PromiseId) -> String {
        let others = slow_items(3, millis, vec![(1, gate.clone())]);
        let (mut writer, groups) = AgentStream::new();
        spawn_local(async move {
            let first = slow_items(2, millis, vec![(1, gate.clone())]);
            writer.write_one(first).await.unwrap();
            await_promise(&gate).await;
            writer
                .write_one(slow_items(2, millis, vec![]))
                .await
                .unwrap();
            writer.close().await.unwrap();
        });
        SerialWaiterClient::upsert(target)
            .await
            .read_groups(groups, others)
            .await
    }

    async fn read_items_of(
        &self,
        tag: String,
        target: String,
        count: u32,
        millis: u64,
        gates: Vec<(u32, PromiseId)>,
    ) -> String {
        let heap = computed_heap(1);
        let items = OverlappingWalkersClient::upsert(target)
            .await
            .items(count, millis, gates)
            .await;
        let answers = read_with_requests(&format!("{tag}-"), items, millis, |answer| {
            self.log.borrow_mut().push(answer.to_string())
        })
        .await;
        format!("{:x} {answers}", checksum(&heap))
    }

    async fn return_then_walk(&self, tag: String, millis: u64, naps: u32) -> String {
        work_in_background(tag, millis, naps, self.log.clone())
    }

    fn answers(
        &self,
        tag: String,
        count: u32,
        millis: u64,
        failure: Option<String>,
        gates: Vec<(u32, PromiseId)>,
    ) -> AgentStream<String> {
        write_answers(
            computed_heap(1),
            tag,
            count,
            millis,
            failure,
            gates,
            self.log.clone(),
        )
    }

    fn bytes(&self, count: u8, millis: u64) -> AgentStream<u8> {
        let (mut writer, bytes) = AgentStream::new();
        spawn_local(async move {
            let heap = computed_heap(1);
            for group in 0..count {
                nap(millis).await;
                writer
                    .write_all((0..3).map(|byte| 3 * group + byte))
                    .await
                    .unwrap();
            }
            writer
                .write_all(checksum(&heap).to_le_bytes())
                .await
                .unwrap();
            writer.close().await.unwrap();
        });
        bytes
    }

    fn log(&self) -> Vec<String> {
        self.log.borrow().clone()
    }
}

/// A serial agent whose invocations wait for a promise, for another agent, and for a timer between
/// other host calls.
#[agent_definition(snapshotting = "enabled", snapshot_kind = "runtime-image")]
pub trait SerialWaiter {
    fn new(name: String) -> Self;
    async fn create_gate(&mut self) -> PromiseId;
    /// Fills a heap in `rounds` rounds, waits for `gate`, and sends a request.
    async fn wait_for_gate(&mut self, gate: PromiseId, rounds: u64) -> String;
    /// Fills a heap in `rounds` rounds, calls `walk` of the walkers `target` and waits for its
    /// result in the call, then sends a request.
    async fn call_walk(&mut self, target: String, rounds: u64, millis: u64, naps: u32) -> String;
    /// As `call_walk`, but triggers `walk` and awaits its invocation.
    async fn await_walk(&mut self, target: String, rounds: u64, millis: u64, naps: u32) -> String;
    /// Fills a heap, derives a scope card, waits for a timer of `millis`, and derives another one.
    /// Keeps the IDs of both cards. The methods below fill a heap too.
    async fn derive_around_timer(&mut self, millis: u64) -> String;
    /// Waits for the cancel request of the invocation, for a timer of `millis`, and for the cancel
    /// request again.
    async fn wait_for_cancel_around_timer(&mut self, millis: u64) -> String;
    /// Waits for a timer of `millis`, and then for the cancel request of the invocation.
    async fn wait_for_cancel_after_timer(&mut self, millis: u64) -> String;
    /// Sends `before` requests, each with a call of the walkers `target`, then waits for a timer of
    /// `millis` and sends `after` more.
    async fn calls_around_timer(
        &mut self,
        target: String,
        before: u32,
        millis: u64,
        after: u32,
    ) -> String;
    /// Fills a heap and requests `path`. Reads the body of the response at most `piece` bytes at a
    /// time, with a timer of `millis` after each read, and gives its length and checksum. Awaits
    /// the transmission of the request beside the body with `await_transmission`, else drops it.
    async fn read_body_slowly(
        &mut self,
        path: String,
        piece: u32,
        millis: u64,
        await_transmission: bool,
    ) -> String;
    /// Requests `path` and gives the answer. With a `question`, posts it with the HTTP client of
    /// the SDK, which awaits the transmission beside the response. The request has a
    /// `Content-Length` header with `has_length`.
    async fn ask(&mut self, path: String, question: Option<String>, has_length: bool) -> String;
    /// Requests `path`. Waits for a timer of `millis` with the unread response and the future of
    /// the transmission, and again with the future of the trailers.
    async fn read_in_stages(&mut self, path: String, millis: u64) -> String;
    /// Sends a request. It fails with `https`, because the peer does not speak TLS. With
    /// `failed_trailers`, its trailers future gives an error. Drops the response, commits the
    /// oplog, waits for a timer of `millis`, and tells whether the future of the transmission gives a success.
    async fn await_transmission_after_timer(
        &mut self,
        https: bool,
        failed_trailers: bool,
        millis: u64,
    ) -> String;
    /// Requests `path` with contents in two writes, which the host does not send for a `GET`.
    /// Gives how many of the writes ended within `millis`, before the response.
    async fn write_unsent_contents(&mut self, path: String, millis: u64) -> String;
    /// Reads the items of `input` to the end and sends a request for each. Then waits for a
    /// timer of `millis` before it reads the outcome of the stream.
    async fn read_items(&mut self, input: AgentStream<String>, millis: u64) -> String;
    /// As `read_items`, for the `items` of the walkers `target`, which has the promises of `gates`.
    async fn read_items_of(
        &mut self,
        target: String,
        count: u32,
        millis: u64,
        gates: Vec<(u32, PromiseId)>,
    ) -> String;
    /// As `read_items_of`, but cancels a read that gives no item within `patience`, and reads
    /// again.
    async fn read_items_with_cancels(
        &mut self,
        target: String,
        count: u32,
        millis: u64,
        patience: u64,
    ) -> String;
    /// Reads the `answers` of the walkers `target`, which has the promises of `gates`, and gives
    /// them with the outcome of the stream.
    async fn read_answers_of(
        &mut self,
        target: String,
        tag: String,
        count: u32,
        millis: u64,
        failure: Option<String>,
        gates: Vec<(u32, PromiseId)>,
    ) -> String;
    /// Waits for a timer of `before` with a heap, and gives the `answers` of the walkers without a
    /// failure. The count of the items that the reader took goes to `finished`.
    async fn answers(
        &mut self,
        tag: String,
        count: u32,
        before: u64,
        millis: u64,
    ) -> AgentStream<String>;
    /// Reads the `answers` of the waiter `target`.
    async fn read_answers_of_waiter(
        &mut self,
        target: String,
        tag: String,
        count: u32,
        before: u64,
        millis: u64,
    ) -> String;
    /// Gives a stream of two answers, and waits for the promise `gate` between them. The count of the
    /// items that the reader took goes to `finished`.
    async fn answers_around_gate(&mut self, tag: String, gate: PromiseId) -> AgentStream<String>;
    /// Reads one of the `answers_around_gate` of the waiter `target`, and drops the stream after the
    /// promise `own_gate`.
    async fn drop_answers_of_waiter(
        &mut self,
        target: String,
        tag: String,
        gate: PromiseId,
        own_gate: PromiseId,
    ) -> String;
    /// Gives a stream of `first` and `second`, with a timer of `millis` between them. Another
    /// timer, three times as long, starts before the first item, and the stream ends after it.
    async fn items_during_timer(&mut self, millis: u64) -> AgentStream<String>;
    /// Reads the `items_during_timer` of the waiter `target`.
    async fn read_items_during_timer_of(&mut self, target: String, millis: u64) -> String;
    /// Gives a stream of the item `only`. After its end the guest works in the background, as in
    /// `return_then_work`, with the tag `work`.
    async fn item_then_work(&mut self, millis: u64, naps: u32) -> AgentStream<String>;
    /// Reads the `item_then_work` of the waiter `target`.
    async fn read_item_then_work_of(&mut self, target: String, millis: u64, naps: u32) -> String;
    /// Gives a stream whose only item says how many scope cards the wallet lists after a timer of
    /// `millis`. It goes to `finished` too.
    async fn stream_scope_cards(&mut self, millis: u64) -> AgentStream<String>;
    /// Reads the `stream_scope_cards` of the waiter `target`, called with a scope card.
    async fn lend_scope_card_to_stream(&mut self, target: String, millis: u64) -> String;
    /// Reads the `bytes` of the walkers `target`.
    async fn read_bytes_of(&mut self, target: String, count: u8, millis: u64) -> Vec<u8>;
    /// Reads one of the `answers` of the walkers `target` and drops the stream.
    async fn drop_answers_of(&mut self, target: String, tag: String, millis: u64) -> String;
    /// Reads one of the `items` of the walkers `target` and drops the stream. Waits for a timer of
    /// `millis`, and then as long for the outcome of the stream.
    async fn drop_items_of(&mut self, target: String, count: u32, millis: u64) -> String;
    /// Reads the items of the first group and the `others` at the same time, and then those of the
    /// second group. Sends a request for each.
    async fn read_groups(
        &mut self,
        groups: AgentStream<AgentStream<String>>,
        others: AgentStream<String>,
    ) -> String;
    /// Gives a result at once, and goes on with `work_in_background`, which keeps its result too.
    async fn return_then_work(&mut self, millis: u64, naps: u32) -> String;
    /// As `return_then_work`, but ends as a cancelled invocation.
    async fn cancel_then_work(&mut self, millis: u64, naps: u32) -> Result<String, Cancelled>;
    /// As `cancel_then_work`, for a method that otherwise gives a stream.
    async fn cancel_stream_then_work(
        &mut self,
        millis: u64,
        naps: u32,
    ) -> Result<AgentStream<String>, Cancelled>;
    /// As `return_then_work`, but gives no stream where it can give one.
    async fn no_stream_then_work(&mut self, millis: u64, naps: u32) -> Option<AgentStream<String>>;
    /// Starts a request to `path` and a timer of `millis` before its result. The background work
    /// waits for both, sends another request and keeps the answers.
    async fn return_with_open_calls(&mut self, path: String, millis: u64) -> String;
    /// Calls `count_scope_cards_around_return` of the waiter `target` with a scope card.
    async fn lend_scope_card(&mut self, target: String, millis: u64) -> u32;
    /// Gives how many scope cards the wallet lists. The background work waits for a timer of
    /// `millis` and keeps how many it lists then.
    async fn count_scope_cards_around_return(&mut self, millis: u64) -> u32;
    /// Runs a custom durable operation that sends the request `dropped`, connects to `url` and then
    /// receives until the connection ends. Drops the operation after a timer of `millis`, and goes on
    /// with `requests_around_timer`.
    async fn drop_operation(&mut self, url: String, millis: u64) -> String;
    /// Runs a custom durable operation that sends the request `inside` and waits for `gate`, and goes
    /// on with `requests_around_timer`.
    async fn finish_operation(&mut self, gate: PromiseId, millis: u64) -> String;
    /// Connects to `url` and receives two messages, the second one within `timeout` milliseconds if
    /// that is given. A lost connection is opened again with `reconnects`.
    async fn receive_twice(
        &mut self,
        url: String,
        reconnects: bool,
        timeout: Option<u64>,
    ) -> String;
    /// Connects to `url` and receives a message. Then receives one within `timeout` milliseconds,
    /// and beside that sends a text of `bytes` bytes, or receives without a timeout if that is 0.
    /// A lost connection is opened again with `reconnects`.
    async fn receive_beside(
        &mut self,
        url: String,
        reconnects: bool,
        bytes: u32,
        timeout: u64,
    ) -> String;
    /// Connects to `url` and receives a message. Then drops a receive and a receive with a timeout
    /// after a timer of `millis` each, and goes on with `requests_around_timer`. Then receives once
    /// more, and waits for a last timer.
    async fn drop_receives(&mut self, url: String, millis: u64) -> String;
    /// Connects to `port` and reads at most `first` bytes. Waits for a timer of `millis`, and reads
    /// until the stream ends. Gives both parts, and after the same timer the result of the stream.
    async fn receive_tcp(&mut self, port: u16, first: u32, millis: u64) -> String;
    /// Connects to `port` and writes `first`. Waits for a timer of `millis`, writes `bytes` bytes and
    /// closes the stream. Gives how many of these bytes were accepted, and the result of the stream.
    async fn send_tcp(&mut self, port: u16, millis: u64, bytes: u32) -> String;
    /// Connects to `port` and reads at most `first` bytes. Then writes `bytes` bytes to the same
    /// connection and closes that stream, and reads until the other one ends. Gives the first bytes, how
    /// many of its own were accepted, the result of the send, and the rest with the result of the receive.
    async fn exchange_tcp(&mut self, port: u16, first: u32, bytes: u32) -> String;
    /// Connects to `port`, and keeps the stream that it receives.
    async fn keep_tcp(&mut self, port: u16);
    /// Waits for a timer of `millis`, and reads the kept stream as `receive_tcp` does.
    async fn receive_kept_tcp(&mut self, millis: u64) -> String;
    /// Adds 5 to the value of the row 1 of `table` in the Postgres database at `address`, and gives
    /// how many rows changed.
    async fn update_row(&mut self, address: String, table: String) -> String;
    /// Locks that row and gives its value.
    async fn query_row(&mut self, address: String, table: String) -> String;
    /// As `query_row`, through a result stream. Then reads the stream again.
    async fn stream_row(&mut self, address: String, table: String) -> String;
    /// As `stream_row`, but the first read is for the columns.
    async fn stream_columns(&mut self, address: String, table: String) -> String;
    /// As `update_row`, in a transaction. Waits for a timer of `millis` before the commit and for
    /// another one after it.
    async fn update_row_in_transaction(
        &mut self,
        address: String,
        table: String,
        millis: u64,
    ) -> String;
    /// Adds 1 to the value of that row if a string of three bits still has them, and gives how many rows
    /// changed.
    async fn add_one_if_three_bits(&mut self, address: String, table: String) -> String;
    /// Keeps a lazy string of `bits` bits during `update_row`, and gives how many bits it then has.
    async fn update_row_beside_bits(&mut self, address: String, table: String, bits: u32)
    -> String;
    /// Commits a transaction and waits for a timer of `millis`. Then gives the results of a statement in
    /// the transaction that ended.
    async fn use_ended_transaction(&mut self, address: String, millis: u64) -> String;
    /// As `update_row`, but drops the call after a timer of `millis`, and goes on with
    /// `requests_around_timer`. The call is in a custom durable operation with `in_operation`.
    async fn drop_update(
        &mut self,
        address: String,
        table: String,
        in_operation: bool,
        millis: u64,
    ) -> String;
    /// The results of the methods above so far.
    fn finished(&self) -> Vec<String>;
    /// The IDs of the scope cards that `derive_around_timer` derived.
    fn derived_cards(&self) -> Vec<CardId>;
}

type TcpResult = FutureReader<Result<(), SocketError>>;

async fn connect_tcp(port: u16) -> TcpSocket {
    let socket = TcpSocket::create(IpAddressFamily::Ipv4).unwrap();
    let address = Ipv4SocketAddress {
        address: (127, 0, 0, 1),
        port,
    };
    socket
        .connect(IpSocketAddress::Ipv4(address))
        .await
        .unwrap();
    socket
}

/// The bytes of a TCP stream until its end, and its result after a timer of `millis`.
async fn rest_of_tcp(mut stream: StreamReader<u8>, result: TcpResult, millis: u64) -> String {
    let mut rest = Vec::new();
    loop {
        let (status, bytes) = stream.read(Vec::with_capacity(16)).await;
        rest.extend(bytes);
        if !matches!(status, StreamResult::Complete(_)) {
            break;
        }
    }
    let rest = String::from_utf8(rest).unwrap();
    nap(millis).await;
    format!("{rest:?} {}", tcp_result(result).await)
}

async fn tcp_result(result: TcpResult) -> String {
    match result.await {
        Ok(()) => "closed".to_string(),
        Err(SocketError::ConnectionBroken) => "connection-broken".to_string(),
        Err(error) => format!("{error:?}"),
    }
}

/// Runs `body` as the custom durable operation `name`.
async fn custom_operation<F: Future<Output = String>>(
    name: &'static str,
    body: impl FnOnce() -> F,
) -> String {
    Durability::<String, String>::new("golem-it", name, DurableFunctionType::WriteRemote, &())
        .run_infallible_async(body)
        .await
}

/// Sends a request, waits for a timer of twice `millis`, and sends another request.
async fn requests_around_timer(millis: u64) -> String {
    let before = request("before").await;
    nap(2 * millis).await;
    let after = request("after").await;
    format!("{before} {after}")
}

/// The text that a receive gave.
fn received(result: Result<Option<WebSocketMessage>, WebSocketError>) -> String {
    match result {
        Ok(Some(WebSocketMessage::Text(text))) => text,
        Ok(Some(WebSocketMessage::Binary(bytes))) => format!("{} bytes", bytes.len()),
        Ok(None) => "timeout".to_string(),
        Err(WebSocketError::SessionLost) => "session-lost".to_string(),
        Err(error) => format!("{error:?}"),
    }
}

/// The statement that adds the first parameter to the value of each row in the second one.
fn update_of(table: &str) -> String {
    format!("UPDATE {table} SET v = v + $1 WHERE k = ANY($2)")
}

fn update_params() -> Vec<PgValue> {
    let keys = vec![PgLazyValue::new(PgValue::Int4(1))];
    vec![PgValue::Int4(5), PgValue::Array(keys)]
}

/// The statement that locks the row 1 and reads its value.
fn select_of(table: &str) -> String {
    format!("SELECT v FROM {table} WHERE k = 1 FOR UPDATE")
}

fn database_result<T>(result: Result<T, PgError>, show: impl FnOnce(T) -> String) -> String {
    match result {
        Ok(value) => show(value),
        Err(PgError::ResourceLost(_)) => "resource-lost".to_string(),
        Err(error) => format!("{error:?}"),
    }
}

fn values_of(rows: Vec<PgRow>) -> String {
    rows.into_iter()
        .flat_map(|row| row.values)
        .map(|value| match value {
            PgValue::Int4(value) => value.to_string(),
            other => format!("{other:?}"),
        })
        .collect::<Vec<_>>()
        .join(",")
}

async fn next_row(stream: &PgStream) -> String {
    database_result(stream.get_next().await, |rows| {
        rows.map_or("end".to_string(), values_of)
    })
}

/// How many scope cards the wallet lists.
async fn count_scope_cards() -> u32 {
    let cards = labelled_wallet().await;
    cards.iter().filter(|(kind, _)| *kind == "scope").count() as u32
}

struct SerialWaiterImpl {
    finished: Rc<RefCell<Vec<String>>>,
    derived_cards: Vec<CardId>,
    tcp: Option<(StreamReader<u8>, TcpResult)>,
}

impl SerialWaiterImpl {
    fn finish(&mut self, result: String) -> String {
        self.finished.borrow_mut().push(result.clone());
        result
    }
}

#[agent_implementation]
impl SerialWaiter for SerialWaiterImpl {
    fn new(_name: String) -> Self {
        Self {
            finished: Rc::default(),
            derived_cards: Vec::new(),
            tcp: None,
        }
    }

    async fn create_gate(&mut self) -> PromiseId {
        create_promise().await
    }

    async fn wait_for_gate(&mut self, gate: PromiseId, rounds: u64) -> String {
        let heap = computed_heap(rounds);
        let opened = String::from_utf8(await_promise(&gate).await).unwrap();
        let answer = request("opened").await;
        self.finish(format!("{:x} {opened} {answer}", checksum(&heap)))
    }

    async fn call_walk(&mut self, target: String, rounds: u64, millis: u64, naps: u32) -> String {
        let heap = computed_heap(rounds);
        let walkers = OverlappingWalkersClient::upsert(target).await;
        let walk = walkers.walk("called".to_string(), 1, millis, naps).await;
        let answer = request("returned").await;
        self.finish(format!("{:x} {walk} {answer}", checksum(&heap)))
    }

    async fn await_walk(&mut self, target: String, rounds: u64, millis: u64, naps: u32) -> String {
        let heap = computed_heap(rounds);
        let walkers = OverlappingWalkersClient::upsert(target).await;
        let invocation = walkers
            .trigger_walk("called".to_string(), 1, millis, naps)
            .await
            .unwrap();
        let walk = invocation.await_result().await.unwrap();
        let answer = request("returned").await;
        self.finish(format!("{:x} {walk} {answer}", checksum(&heap)))
    }

    async fn read_items(&mut self, input: AgentStream<String>, millis: u64) -> String {
        let heap = computed_heap(1);
        let answers = read_with_requests("", input, millis, |_| ()).await;
        self.finish(format!("{:x} {answers}", checksum(&heap)))
    }

    async fn read_items_of(
        &mut self,
        target: String,
        count: u32,
        millis: u64,
        gates: Vec<(u32, PromiseId)>,
    ) -> String {
        let heap = computed_heap(1);
        let walkers = OverlappingWalkersClient::upsert(target).await;
        let items = walkers.items(count, millis, gates).await;
        let answers = read_with_requests("", items, millis, |_| ()).await;
        self.finish(format!("{:x} {answers}", checksum(&heap)))
    }

    async fn read_items_with_cancels(
        &mut self,
        target: String,
        count: u32,
        millis: u64,
        patience: u64,
    ) -> String {
        let heap = computed_heap(1);
        let walkers = OverlappingWalkersClient::upsert(target).await;
        let (mut items, outcome) = walkers
            .items(count, millis, vec![])
            .await
            .into_raw()
            .await
            .unwrap();
        let mut answers = Vec::new();
        while answers.len() < count as usize {
            let mut read = pin!(items.read(Vec::with_capacity(1)));
            let mut patience = pin!(nap(patience));
            let done = std::future::poll_fn(|cx| match read.as_mut().poll(cx) {
                Poll::Ready((_, got)) => Poll::Ready(Some(got)),
                Poll::Pending => patience.as_mut().poll(cx).map(|_| None),
            })
            .await;
            let mut got = match done {
                Some(got) => got,
                None => read.as_mut().cancel().1,
            };
            if let Some(item) = got.pop() {
                let item: String = direct::decode(item).unwrap();
                answers.push(request(&item).await);
            }
        }
        assert!(items.next().await.is_none());
        outcome.await.expect("the stream ends without an error");
        self.finish(format!("{:x} {}", checksum(&heap), answers.join(";")))
    }

    async fn read_answers_of(
        &mut self,
        target: String,
        tag: String,
        count: u32,
        millis: u64,
        failure: Option<String>,
        gates: Vec<(u32, PromiseId)>,
    ) -> String {
        let walkers = OverlappingWalkersClient::upsert(target).await;
        read_answers(walkers.answers(tag, count, millis, failure, gates).await).await
    }

    async fn answers(
        &mut self,
        tag: String,
        count: u32,
        before: u64,
        millis: u64,
    ) -> AgentStream<String> {
        let heap = computed_heap(1);
        nap(before).await;
        write_answers(
            heap,
            tag,
            count,
            millis,
            None,
            vec![],
            self.finished.clone(),
        )
    }

    async fn read_answers_of_waiter(
        &mut self,
        target: String,
        tag: String,
        count: u32,
        before: u64,
        millis: u64,
    ) -> String {
        let mut waiter = SerialWaiterClient::upsert(target).await;
        read_answers(waiter.answers(tag, count, before, millis).await).await
    }

    async fn answers_around_gate(&mut self, tag: String, gate: PromiseId) -> AgentStream<String> {
        let heap = computed_heap(1);
        let finished = self.finished.clone();
        let (mut writer, answers) = AgentStream::new();
        spawn_local(async move {
            let answer = request(&format!("{tag}-0")).await;
            let mut taken = u32::from(writer.write_one(answer).await.is_ok());
            await_promise(&gate).await;
            let answer = request(&format!("{tag}-1")).await;
            taken += u32::from(writer.write_one(answer).await.is_ok());
            finished
                .borrow_mut()
                .push(format!("{:x} {tag} {taken}", checksum(&heap)));
        });
        answers
    }

    async fn drop_answers_of_waiter(
        &mut self,
        target: String,
        tag: String,
        gate: PromiseId,
        own_gate: PromiseId,
    ) -> String {
        let mut waiter = SerialWaiterClient::upsert(target).await;
        let mut answers = waiter.answers_around_gate(tag, gate).await;
        let answer = answers.next().await.unwrap().unwrap();
        await_promise(&own_gate).await;
        answer
    }

    async fn items_during_timer(&mut self, millis: u64) -> AgentStream<String> {
        let heap = computed_heap(1);
        let finished = self.finished.clone();
        let (mut writer, items) = AgentStream::new();
        spawn_local(async move {
            let mut timer = pin!(nap(3 * millis));
            // Starts the timer.
            let started = std::future::poll_fn(|cx| Poll::Ready(timer.as_mut().poll(cx))).await;
            assert!(started.is_pending());
            writer.write_one("first".to_string()).await.unwrap();
            nap(millis).await;
            writer.write_one("second".to_string()).await.unwrap();
            timer.await;
            writer.close().await.unwrap();
            finished
                .borrow_mut()
                .push(format!("{:x} written", checksum(&heap)));
        });
        items
    }

    async fn read_items_during_timer_of(&mut self, target: String, millis: u64) -> String {
        let mut waiter = SerialWaiterClient::upsert(target).await;
        read_answers(waiter.items_during_timer(millis).await).await
    }

    async fn item_then_work(&mut self, millis: u64, naps: u32) -> AgentStream<String> {
        let finished = self.finished.clone();
        let (mut writer, items) = AgentStream::new();
        spawn_local(async move {
            writer.write_one("only".to_string()).await.unwrap();
            writer.close().await.unwrap();
            work_in_background("work".to_string(), millis, naps, finished);
        });
        items
    }

    async fn read_item_then_work_of(&mut self, target: String, millis: u64, naps: u32) -> String {
        let mut waiter = SerialWaiterClient::upsert(target).await;
        read_answers(waiter.item_then_work(millis, naps).await).await
    }

    async fn stream_scope_cards(&mut self, millis: u64) -> AgentStream<String> {
        let heap = computed_heap(1);
        let finished = self.finished.clone();
        let (mut writer, counts) = AgentStream::new();
        spawn_local(async move {
            nap(millis).await;
            let count = count_scope_cards().await;
            writer.write_one(count.to_string()).await.unwrap();
            writer.close().await.unwrap();
            finished
                .borrow_mut()
                .push(format!("{:x} {count}", checksum(&heap)));
        });
        counts
    }

    async fn lend_scope_card_to_stream(&mut self, target: String, millis: u64) -> String {
        let card = snapshot_card_recovery::derive_scope_card().await;
        let counts = SerialWaiterClient::upsert(target)
            .await
            .with_scope_card(&card)
            .stream_scope_cards(millis)
            .await;
        read_answers(counts).await
    }

    async fn read_bytes_of(&mut self, target: String, count: u8, millis: u64) -> Vec<u8> {
        let walkers = OverlappingWalkersClient::upsert(target).await;
        walkers.bytes(count, millis).await.collect().await.unwrap()
    }

    async fn drop_answers_of(&mut self, target: String, tag: String, millis: u64) -> String {
        let walkers = OverlappingWalkersClient::upsert(target).await;
        let mut answers = walkers.answers(tag, 2, millis, None, vec![]).await;
        answers.next().await.unwrap().unwrap()
    }

    async fn drop_items_of(&mut self, target: String, count: u32, millis: u64) -> String {
        let heap = computed_heap(1);
        let walkers = OverlappingWalkersClient::upsert(target).await;
        let (mut items, outcome) = walkers
            .items(count, millis, vec![])
            .await
            .into_raw()
            .await
            .unwrap();
        let item: String = direct::decode(items.next().await.unwrap()).unwrap();
        drop(items);
        let answer = request(&item).await;
        nap(millis).await;
        let outcome = (async { format!("{:?}", outcome.await) }, async {
            nap(millis).await;
            "no outcome".to_string()
        })
            .race()
            .await;
        self.finish(format!("{:x} {answer} {outcome}", checksum(&heap)))
    }

    async fn read_groups(
        &mut self,
        mut groups: AgentStream<AgentStream<String>>,
        others: AgentStream<String>,
    ) -> String {
        let heap = computed_heap(1);
        let first = groups.next().await.unwrap().unwrap();
        let (first, others) = (
            read_with_requests("first-", first, 1, |_| ()),
            read_with_requests("other-", others, 1, |_| ()),
        )
            .join()
            .await;
        let second = groups.next().await.unwrap().unwrap();
        let second = read_with_requests("second-", second, 1, |_| ()).await;
        assert!(groups.next().await.is_none());
        self.finish(format!("{:x} {first} {others} {second}", checksum(&heap)))
    }

    async fn derive_around_timer(&mut self, millis: u64) -> String {
        let heap = computed_heap(1);
        let before = id(&derive_scope_card().await).await;
        nap(millis).await;
        let after = id(&derive_scope_card().await).await;
        self.derived_cards = vec![before, after];
        self.finish(format!("{:x} derived", checksum(&heap)))
    }

    async fn wait_for_cancel_around_timer(&mut self, millis: u64) -> String {
        let heap = computed_heap(1);
        cancel_requested().await;
        nap(millis).await;
        cancel_requested().await;
        self.finish(format!("{:x} cancelled around the timer", checksum(&heap)))
    }

    async fn wait_for_cancel_after_timer(&mut self, millis: u64) -> String {
        let heap = computed_heap(1);
        nap(millis).await;
        cancel_requested().await;
        self.finish(format!("{:x} cancelled after the timer", checksum(&heap)))
    }

    async fn calls_around_timer(
        &mut self,
        target: String,
        before: u32,
        millis: u64,
        after: u32,
    ) -> String {
        let heap = computed_heap(1);
        let walkers = OverlappingWalkersClient::upsert(target).await;
        let mut answers = Vec::new();
        for index in 0..before + after {
            if index == before {
                nap(millis).await;
            }
            assert!(walkers.log().await.is_empty());
            answers.push(request(&format!("call-{index}")).await);
        }
        self.finish(format!("{:x} {}", checksum(&heap), answers.join(";")))
    }

    async fn ask(&mut self, path: String, question: Option<String>, has_length: bool) -> String {
        let heap = computed_heap(1);
        let answer = match question {
            None => String::from_utf8(read_body(get(&path).await.0).await).unwrap(),
            Some(question) => {
                let port = std::env::var("PORT").expect("Requires a PORT env var set");
                let mut request =
                    golem_rust::http::Request::post(format!("http://localhost:{port}/{path}"));
                if has_length {
                    request = request.header("content-length", question.len());
                }
                let request = request.body(question.into_bytes()).unwrap();
                let response = golem_rust::http::send(request).await.unwrap();
                golem_rust::http::response_text(response).await.unwrap()
            }
        };
        self.finish(format!("{:x} {answer}", checksum(&heap)))
    }

    async fn read_in_stages(&mut self, path: String, millis: u64) -> String {
        let heap = computed_heap(1);
        let (response, transmitted) = get(&path).await;
        nap(millis).await;
        let (result, result_reader) = wit_future::new::<Result<(), types::ErrorCode>>(|| Ok(()));
        let (stream, trailers) = types::Response::consume_body(response, result_reader);
        let body = String::from_utf8(stream.collect().await).unwrap();
        transmitted.await.expect("the request was sent");
        nap(millis).await;
        trailers.await.expect("the body ends without an error");
        drop(result);
        self.finish(format!("{:x} {body}", checksum(&heap)))
    }

    async fn await_transmission_after_timer(
        &mut self,
        https: bool,
        failed_trailers: bool,
        millis: u64,
    ) -> String {
        let heap = computed_heap(1);
        let scheme = if https {
            types::Scheme::Https
        } else {
            types::Scheme::Http
        };
        let (request, transmitted) = get_request("transmitted", scheme, None, failed_trailers);
        let response = client::send(request).await;
        assert_eq!(response.is_err(), https);
        drop(response);
        oplog_commit(0).await;
        nap(millis).await;
        let transmitted = transmitted.await.is_ok();
        self.finish(format!("{:x} {transmitted}", checksum(&heap)))
    }

    async fn write_unsent_contents(&mut self, path: String, millis: u64) -> String {
        let heap = computed_heap(1);
        let (mut contents, reader) = wit_stream::new::<u8>();
        let (request, transmitted) = get_request(&path, types::Scheme::Http, Some(reader), false);
        drop(transmitted);
        let writes = Cell::new(0);
        let write = async {
            for _ in 0..2 {
                contents.write_all(vec![7; 10]).await;
                writes.set(writes.get() + 1);
            }
        };
        let look = async {
            nap(millis).await;
            writes.get()
        };
        let answer = async { read_body(client::send(request).await.unwrap()).await };
        let ((), ended, answer) = (write, look, answer).join().await;
        let answer = String::from_utf8(answer).unwrap();
        self.finish(format!("{:x} {ended} {answer}", checksum(&heap)))
    }

    async fn read_body_slowly(
        &mut self,
        path: String,
        piece: u32,
        millis: u64,
        await_transmission: bool,
    ) -> String {
        let heap = computed_heap(1);
        let (result, result_reader) = wit_future::new::<Result<(), types::ErrorCode>>(|| Ok(()));
        let (response, transmitted) = get(&path).await;
        let (mut stream, trailers) = types::Response::consume_body(response, result_reader);
        let transmission = async move {
            if await_transmission {
                transmitted.await.expect("the request was sent");
            }
        };
        let read = async move {
            let mut body = Vec::new();
            loop {
                let (status, bytes) = stream.read(Vec::with_capacity(piece as usize)).await;
                body.extend(bytes);
                if !matches!(status, StreamResult::Complete(_)) {
                    break;
                }
                if millis > 0 {
                    nap(millis).await;
                }
            }
            body
        };
        let ((), body) = (transmission, read).join().await;
        trailers.await.expect("the body ends without an error");
        drop(result);
        self.finish(format!(
            "{:x} {} {:x}",
            checksum(&heap),
            body.len(),
            body_checksum(&body)
        ))
    }

    async fn return_then_work(&mut self, millis: u64, naps: u32) -> String {
        work_in_background(
            "background".to_string(),
            millis,
            naps,
            self.finished.clone(),
        )
    }

    async fn cancel_then_work(&mut self, millis: u64, naps: u32) -> Result<String, Cancelled> {
        self.return_then_work(millis, naps).await;
        Err(Cancelled)
    }

    async fn cancel_stream_then_work(
        &mut self,
        millis: u64,
        naps: u32,
    ) -> Result<AgentStream<String>, Cancelled> {
        self.return_then_work(millis, naps).await;
        Err(Cancelled)
    }

    async fn no_stream_then_work(&mut self, millis: u64, naps: u32) -> Option<AgentStream<String>> {
        self.return_then_work(millis, naps).await;
        None
    }

    async fn return_with_open_calls(&mut self, path: String, millis: u64) -> String {
        let heap = computed_heap(1);
        let sum = format!("{:x}", checksum(&heap));
        let finished = self.finished.clone();
        let mut calls = Box::pin(async move { (request(&path), nap(millis)).join().await });
        // Starts both calls.
        let started = std::future::poll_fn(|cx| Poll::Ready(calls.as_mut().poll(cx))).await;
        assert!(started.is_pending());
        spawn_local(async move {
            let (answer, _) = calls.await;
            let last = request("after").await;
            finished
                .borrow_mut()
                .push(format!("{:x} {answer} {last}", checksum(&heap)));
        });
        sum
    }

    async fn lend_scope_card(&mut self, target: String, millis: u64) -> u32 {
        let card = snapshot_card_recovery::derive_scope_card().await;
        SerialWaiterClient::upsert(target)
            .await
            .with_scope_card(&card)
            .count_scope_cards_around_return(millis)
            .await
    }

    async fn count_scope_cards_around_return(&mut self, millis: u64) -> u32 {
        let heap = computed_heap(1);
        let finished = self.finished.clone();
        let count = count_scope_cards().await;
        spawn_local(async move {
            nap(millis).await;
            let result = format!("{:x} {}", checksum(&heap), count_scope_cards().await);
            finished.borrow_mut().push(result);
        });
        count
    }

    async fn drop_operation(&mut self, url: String, millis: u64) -> String {
        let heap = computed_heap(1);
        let operation = custom_operation("dropped", || async {
            request("dropped").await;
            if let Ok(connection) = WebsocketConnection::connect(&url, None, None).await {
                while connection.receive().await.is_ok() {}
            }
            std::future::pending::<String>().await
        });
        let ended = (operation, async {
            nap(millis).await;
            "dropped the operation".to_string()
        })
            .race()
            .await;
        let answers = requests_around_timer(millis).await;
        self.finish(format!("{:x} {ended} {answers}", checksum(&heap)))
    }

    async fn finish_operation(&mut self, gate: PromiseId, millis: u64) -> String {
        let heap = computed_heap(1);
        let inside = custom_operation("finished", || async {
            let answer = request("inside").await;
            await_promise(&gate).await;
            answer
        })
        .await;
        let answers = requests_around_timer(millis).await;
        self.finish(format!("{:x} {inside} {answers}", checksum(&heap)))
    }

    async fn receive_twice(
        &mut self,
        url: String,
        reconnects: bool,
        timeout: Option<u64>,
    ) -> String {
        let heap = computed_heap(1);
        let policy = if reconnects {
            WebSocketReconstructionPolicy::ReconnectAutomatically
        } else {
            WebSocketReconstructionPolicy::ReportConnectionLoss
        };
        let connection = WebsocketConnection::connect(&url, None, Some(policy))
            .await
            .unwrap();
        let first = received(connection.receive().await.map(Some));
        let second = received(match timeout {
            Some(timeout) => connection.receive_with_timeout(timeout).await,
            None => connection.receive().await.map(Some),
        });
        self.finish(format!("{:x} {first} {second}", checksum(&heap)))
    }

    async fn receive_beside(
        &mut self,
        url: String,
        reconnects: bool,
        bytes: u32,
        timeout: u64,
    ) -> String {
        let heap = computed_heap(1);
        let policy = reconnects.then_some(WebSocketReconstructionPolicy::ReconnectAutomatically);
        let connection = WebsocketConnection::connect(&url, None, policy)
            .await
            .unwrap();
        let first = received(connection.receive().await.map(Some));
        let other = async {
            if bytes == 0 {
                return received(connection.receive().await.map(Some));
            }
            let message = WebSocketMessage::Text("x".repeat(bytes as usize));
            match connection.send(&message).await {
                Ok(()) => "sent".to_string(),
                Err(error) => format!("{error:?}"),
            }
        };
        let timed = async { received(connection.receive_with_timeout(timeout).await) };
        let (other, timed) = (other, timed).join().await;
        self.finish(format!("{:x} {first} {other} {timed}", checksum(&heap)))
    }

    async fn drop_receives(&mut self, url: String, millis: u64) -> String {
        let heap = computed_heap(1);
        let connection = WebsocketConnection::connect(&url, None, None)
            .await
            .unwrap();
        let first = received(connection.receive().await.map(Some));
        let patience = || async {
            nap(millis).await;
            "dropped".to_string()
        };
        let receive = async { received(connection.receive().await.map(Some)) };
        let second = (receive, patience()).race().await;
        let receive = async { received(connection.receive_with_timeout(600_000).await) };
        let third = (receive, patience()).race().await;
        let answers = requests_around_timer(millis).await;
        let last = received(connection.receive().await.map(Some));
        nap(millis).await;
        self.finish(format!(
            "{:x} {first} {second} {third} {answers} {last}",
            checksum(&heap)
        ))
    }

    async fn receive_tcp(&mut self, port: u16, first: u32, millis: u64) -> String {
        let heap = computed_heap(1);
        let socket = connect_tcp(port).await;
        let (mut stream, result) = socket.receive();
        let (_, bytes) = stream.read(Vec::with_capacity(first as usize)).await;
        let first = String::from_utf8(bytes).unwrap();
        nap(millis).await;
        let rest = rest_of_tcp(stream, result, millis).await;
        self.finish(format!("{:x} {first:?} {rest}", checksum(&heap)))
    }

    async fn send_tcp(&mut self, port: u16, millis: u64, bytes: u32) -> String {
        let heap = computed_heap(1);
        let socket = connect_tcp(port).await;
        let (mut writer, reader) = wit_stream::new::<u8>();
        let result = socket.send(reader);
        let rest = writer.write_all(b"first".to_vec()).await;
        assert!(rest.is_empty(), "the peer takes the first bytes");
        nap(millis).await;
        let rest = writer.write_all(vec![b'x'; bytes as usize]).await;
        drop(writer);
        let accepted = bytes as usize - rest.len();
        let result = tcp_result(result).await;
        self.finish(format!("{:x} {accepted} {result}", checksum(&heap)))
    }

    async fn exchange_tcp(&mut self, port: u16, first: u32, bytes: u32) -> String {
        let heap = computed_heap(1);
        let socket = connect_tcp(port).await;
        let (mut stream, received) = socket.receive();
        let (mut writer, reader) = wit_stream::new::<u8>();
        let sent = socket.send(reader);
        let (_, first) = stream.read(Vec::with_capacity(first as usize)).await;
        let first = String::from_utf8(first).unwrap();
        let unsent = writer.write_all(vec![b'x'; bytes as usize]).await;
        drop(writer);
        let accepted = bytes as usize - unsent.len();
        let sent = tcp_result(sent).await;
        let rest = rest_of_tcp(stream, received, 0).await;
        self.finish(format!(
            "{:x} {first:?} {accepted} {sent} {rest}",
            checksum(&heap)
        ))
    }

    async fn keep_tcp(&mut self, port: u16) {
        self.tcp = Some(connect_tcp(port).await.receive());
    }

    async fn receive_kept_tcp(&mut self, millis: u64) -> String {
        let heap = computed_heap(1);
        let (stream, result) = self.tcp.take().unwrap();
        nap(millis).await;
        let rest = rest_of_tcp(stream, result, millis).await;
        self.finish(format!("{:x} {rest}", checksum(&heap)))
    }

    async fn update_row(&mut self, address: String, table: String) -> String {
        let heap = computed_heap(1);
        let connection = PgConnection::open(address).await.unwrap();
        let updated = connection.execute(update_of(&table), update_params()).await;
        let updated = database_result(updated, |rows| rows.to_string());
        self.finish(format!("{:x} {updated}", checksum(&heap)))
    }

    async fn query_row(&mut self, address: String, table: String) -> String {
        let heap = computed_heap(1);
        let connection = PgConnection::open(address).await.unwrap();
        let result = connection.query(select_of(&table), vec![]).await;
        let values = database_result(result, |result| values_of(result.rows));
        self.finish(format!("{:x} {values}", checksum(&heap)))
    }

    async fn stream_row(&mut self, address: String, table: String) -> String {
        let heap = computed_heap(1);
        let connection = PgConnection::open(address).await.unwrap();
        let stream = connection
            .query_stream(select_of(&table), vec![])
            .await
            .unwrap();
        let first = next_row(&stream).await;
        let second = next_row(&stream).await;
        self.finish(format!("{:x} {first} {second}", checksum(&heap)))
    }

    async fn stream_columns(&mut self, address: String, table: String) -> String {
        let heap = computed_heap(1);
        let connection = PgConnection::open(address).await.unwrap();
        let stream = connection
            .query_stream(select_of(&table), vec![])
            .await
            .unwrap();
        let columns = database_result(stream.get_columns().await, |columns| {
            let names = columns.into_iter().map(|column| column.name);
            names.collect::<Vec<_>>().join(",")
        });
        let row = next_row(&stream).await;
        self.finish(format!("{:x} {columns} {row}", checksum(&heap)))
    }

    async fn update_row_in_transaction(
        &mut self,
        address: String,
        table: String,
        millis: u64,
    ) -> String {
        let heap = computed_heap(1);
        let connection = PgConnection::open(address).await.unwrap();
        let transaction = connection.begin_transaction().await.unwrap();
        let updated = transaction
            .execute(update_of(&table), update_params())
            .await;
        let updated = database_result(updated, |rows| rows.to_string());
        nap(millis).await;
        let committed = database_result(transaction.commit().await, |()| "committed".to_string());
        nap(millis).await;
        self.finish(format!("{:x} {updated} {committed}", checksum(&heap)))
    }

    async fn add_one_if_three_bits(&mut self, address: String, table: String) -> String {
        let heap = computed_heap(1);
        let connection = PgConnection::open(address).await.unwrap();
        let bits = PgValue::Varbit(vec![true, false, true]);
        let statement = format!("UPDATE {table} SET v = v + 1 WHERE k = 1 AND $1 = B'101'");
        let updated = connection.execute(statement, vec![bits]).await;
        let updated = database_result(updated, |rows| rows.to_string());
        self.finish(format!("{:x} {updated}", checksum(&heap)))
    }

    async fn update_row_beside_bits(
        &mut self,
        address: String,
        table: String,
        bits: u32,
    ) -> String {
        let heap = computed_heap(1);
        let kept = PgLazyValue::new(PgValue::Varbit(vec![true; bits as usize]));
        let connection = PgConnection::open(address).await.unwrap();
        let updated = connection.execute(update_of(&table), update_params()).await;
        let updated = database_result(updated, |rows| rows.to_string());
        let PgValue::Varbit(kept) = kept.get() else {
            panic!("the lazy value is a bit string");
        };
        self.finish(format!("{:x} {updated} {}", checksum(&heap), kept.len()))
    }

    async fn use_ended_transaction(&mut self, address: String, millis: u64) -> String {
        let heap = computed_heap(1);
        let connection = PgConnection::open(address).await.unwrap();
        let transaction = connection.begin_transaction().await.unwrap();
        transaction.commit().await.unwrap();
        nap(millis).await;
        let result = transaction.execute("SELECT 1".to_string(), vec![]).await;
        let result = database_result(result, |rows| rows.to_string());
        self.finish(format!("{:x} {result}", checksum(&heap)))
    }

    async fn drop_update(
        &mut self,
        address: String,
        table: String,
        in_operation: bool,
        millis: u64,
    ) -> String {
        let heap = computed_heap(1);
        let connection = PgConnection::open(address).await.unwrap();
        let update = || async {
            let updated = connection.execute(update_of(&table), update_params()).await;
            database_result(updated, |rows| rows.to_string())
        };
        let update = async {
            if in_operation {
                custom_operation("dropped", update).await
            } else {
                update().await
            }
        };
        let patience = async {
            nap(millis).await;
            "dropped".to_string()
        };
        let first = (update, patience).race().await;
        let answers = requests_around_timer(millis).await;
        self.finish(format!("{:x} {first} {answers}", checksum(&heap)))
    }

    fn finished(&self) -> Vec<String> {
        self.finished.borrow().clone()
    }

    fn derived_cards(&self) -> Vec<CardId> {
        self.derived_cards.clone()
    }
}
