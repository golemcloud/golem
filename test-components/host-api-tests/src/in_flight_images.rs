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
use golem_rust::golem_schema::CardId;
use golem_rust::schema::wit::direct;
use golem_rust::wasip3::http::{client, types};
use golem_rust::wasip3::wit_bindgen::{FutureReader, StreamReader, StreamResult};
use golem_rust::wasip3::{wit_future, wit_stream};
use golem_rust::{
    PromiseId, agent_definition, agent_implementation, await_promise, create_promise, oplog_commit,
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

/// A stream of `item-0` to `item-<count - 1>`, with a timer of `millis` before each.
fn slow_items(count: u32, millis: u64) -> AgentStream<String> {
    let (mut writer, items) = AgentStream::new();
    spawn_local(async move {
        for index in 0..count {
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
    /// Fills a heap in `rounds` rounds, then takes `naps` steps: a timer of `millis` and a
    /// request. Each answer also goes to the shared log.
    async fn walk(&self, tag: String, rounds: u64, millis: u64, naps: u32) -> String;
    /// Sends requests to `path` until a walk finished, each as soon as it has the answer to the one
    /// before, and gives their count.
    async fn requests_until_a_walk_finished(&self, path: String) -> u32;
    /// Waits, without a host call of its own, until `count` walks finished, and gives the log.
    async fn walks_finished(&self, count: u32) -> Vec<String>;
    /// Gives a stream of `count` items, with a timer of `millis` before each.
    fn items(&self, count: u32, millis: u64) -> AgentStream<String>;
    /// Calls `read_items` of the waiter `target` with such a stream, and gives its result.
    async fn send_items(&self, target: String, count: u32, millis: u64) -> String;
    /// Calls `read_groups` of the waiter `target` with two groups of two items, of which it sends
    /// the second one long after the first, and three other items. Gives its result.
    async fn send_groups(&self, target: String, millis: u64) -> String;
    /// Fills a heap, reads the `items` of the walkers `target` and sends a request with the `tag`
    /// for each. Each answer also goes to the shared log.
    async fn read_items_of(&self, tag: String, target: String, count: u32, millis: u64) -> String;
    /// Gives a result at once, and goes on with `work_in_background`, which adds to the shared log.
    async fn return_then_walk(&self, tag: String, millis: u64, naps: u32) -> String;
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

    fn items(&self, count: u32, millis: u64) -> AgentStream<String> {
        slow_items(count, millis)
    }

    async fn send_items(&self, target: String, count: u32, millis: u64) -> String {
        SerialWaiterClient::upsert(target)
            .await
            .read_items(slow_items(count, millis), millis)
            .await
    }

    async fn send_groups(&self, target: String, millis: u64) -> String {
        let (mut writer, groups) = AgentStream::new();
        spawn_local(async move {
            writer.write_one(slow_items(2, millis)).await.unwrap();
            nap(4 * millis).await;
            writer.write_one(slow_items(2, millis)).await.unwrap();
            writer.close().await.unwrap();
        });
        SerialWaiterClient::upsert(target)
            .await
            .read_groups(groups, slow_items(3, millis))
            .await
    }

    async fn read_items_of(&self, tag: String, target: String, count: u32, millis: u64) -> String {
        let heap = computed_heap(1);
        let items = OverlappingWalkersClient::upsert(target)
            .await
            .items(count, millis)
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
    /// As `read_items`, for the `items` of the walkers `target`.
    async fn read_items_of(&mut self, target: String, count: u32, millis: u64) -> String;
    /// As `read_items_of`, but cancels a read that gives no item within `patience`, and reads
    /// again.
    async fn read_items_with_cancels(
        &mut self,
        target: String,
        count: u32,
        millis: u64,
        patience: u64,
    ) -> String;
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
    /// Starts a request to `path` and a timer of `millis` before its result. The background work
    /// waits for both, sends another request and keeps the answers.
    async fn return_with_open_calls(&mut self, path: String, millis: u64) -> String;
    /// Calls `count_scope_cards_around_return` of the waiter `target` with a scope card.
    async fn lend_scope_card(&mut self, target: String, millis: u64) -> u32;
    /// Gives how many scope cards the wallet lists. The background work waits for a timer of
    /// `millis` and keeps how many it lists then.
    async fn count_scope_cards_around_return(&mut self, millis: u64) -> u32;
    /// The results of the methods above so far.
    fn finished(&self) -> Vec<String>;
    /// The IDs of the scope cards that `derive_around_timer` derived.
    fn derived_cards(&self) -> Vec<CardId>;
}

/// How many scope cards the wallet lists.
async fn count_scope_cards() -> u32 {
    let cards = labelled_wallet().await;
    cards.iter().filter(|(kind, _)| *kind == "scope").count() as u32
}

struct SerialWaiterImpl {
    finished: Rc<RefCell<Vec<String>>>,
    derived_cards: Vec<CardId>,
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

    async fn read_items_of(&mut self, target: String, count: u32, millis: u64) -> String {
        let heap = computed_heap(1);
        let walkers = OverlappingWalkersClient::upsert(target).await;
        let items = walkers.items(count, millis).await;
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
        let (mut items, outcome) = walkers.items(count, millis).await.into_raw().await.unwrap();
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

    async fn drop_items_of(&mut self, target: String, count: u32, millis: u64) -> String {
        let heap = computed_heap(1);
        let walkers = OverlappingWalkersClient::upsert(target).await;
        let (mut items, outcome) = walkers.items(count, millis).await.into_raw().await.unwrap();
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

    fn finished(&self) -> Vec<String> {
        self.finished.borrow().clone()
    }

    fn derived_cards(&self) -> Vec<CardId> {
        self.derived_cards.clone()
    }
}
