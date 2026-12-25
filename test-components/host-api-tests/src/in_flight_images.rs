//! Agents whose invocations keep state on the stack, on the heap and in the agent value while
//! they wait, for the tests of runtime images that are taken while invocations run.

use crate::snapshot_card_recovery::raw::{derive_scope_card, id};
use futures_concurrency::prelude::*;
use golem_rust::bindings::golem::agent::invocation_context::cancel_requested;
use golem_rust::golem_schema::CardId;
use golem_rust::{
    PromiseId, agent_definition, agent_implementation, await_promise, create_promise,
};
use std::cell::{Cell, RefCell};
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
    /// Waits, without a host call of its own, until `count` walks finished, and gives the log.
    async fn walks_finished(&self, count: u32) -> Vec<String>;
    /// The shared log.
    fn log(&self) -> Vec<String>;
}

struct OverlappingWalkersImpl {
    log: RefCell<Vec<String>>,
    walks: Cell<u32>,
    waiting: RefCell<Vec<Waker>>,
}

#[agent_implementation]
impl OverlappingWalkers for OverlappingWalkersImpl {
    fn new(_name: String) -> Self {
        Self {
            log: RefCell::default(),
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
    /// The results of the methods above so far.
    fn finished(&self) -> Vec<String>;
    /// The IDs of the scope cards that `derive_around_timer` derived.
    fn derived_cards(&self) -> Vec<CardId>;
}

struct SerialWaiterImpl {
    finished: Vec<String>,
    derived_cards: Vec<CardId>,
}

impl SerialWaiterImpl {
    fn finish(&mut self, result: String) -> String {
        self.finished.push(result.clone());
        result
    }
}

#[agent_implementation]
impl SerialWaiter for SerialWaiterImpl {
    fn new(_name: String) -> Self {
        Self {
            finished: Vec::new(),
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

    fn finished(&self) -> Vec<String> {
        self.finished.clone()
    }

    fn derived_cards(&self) -> Vec<CardId> {
        self.derived_cards.clone()
    }
}
