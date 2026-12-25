//! Agents whose invocations keep state on the stack, on the heap and in the agent value while
//! they wait, for the tests of runtime images that are taken while invocations run.

use futures_concurrency::prelude::*;
use golem_rust::{agent_definition, agent_implementation};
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
