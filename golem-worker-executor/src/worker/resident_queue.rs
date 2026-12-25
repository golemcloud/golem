// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use super::QueuedWorkerInvocation;
use futures::channel::oneshot;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::collections::VecDeque;

/// What waits for the invocation loop of a worker without being durable: the resident work that
/// the loop runs, and the external file reads and listings that wait until the loop publishes a
/// resident filesystem generation. A residency wait is not work: the loop never selects it, it
/// answers all of them when it publishes. Both kinds share one lifecycle: a recoverable unload
/// keeps them, a terminal stop fails them, and a caller that stopped waiting is pruned.
#[derive(Debug, Default)]
pub struct ResidentQueue {
    work: VecDeque<QueuedWorkerInvocation>,
    residency_waits: Vec<oneshot::Sender<Result<(), WorkerExecutorError>>>,
}

impl ResidentQueue {
    pub fn push_back(&mut self, work: QueuedWorkerInvocation) {
        self.prune_abandoned();
        self.work.push_back(work);
    }

    pub fn push_front(&mut self, work: QueuedWorkerInvocation) {
        self.prune_abandoned();
        self.work.push_front(work);
    }

    /// Queues a wait for the next published residency. The receiver gets `Ok` at the publication,
    /// or the error of a stop that fails the queue.
    pub fn wait_for_residency(&mut self) -> oneshot::Receiver<Result<(), WorkerExecutorError>> {
        self.prune_abandoned();
        let (sender, receiver) = oneshot::channel();
        self.residency_waits.push(sender);
        receiver
    }

    /// The next resident work, in arrival order.
    pub fn pop_work(&mut self) -> Option<QueuedWorkerInvocation> {
        self.work.pop_front()
    }

    /// The next resident work that runs beside the invocations of a busy period, in arrival
    /// order. Work that waits for idle stays queued.
    pub fn pop_work_beside_invocations(&mut self) -> Option<QueuedWorkerInvocation> {
        let index = self.work.iter().position(|work| !work.waits_for_idle())?;
        self.work.remove(index)
    }

    /// Queues a guest snapshot as the next work, unless one is queued already: one snapshot
    /// covers every due point that passed while it waited.
    pub fn push_snapshot_front(&mut self) {
        if !self
            .work
            .iter()
            .any(|work| matches!(work, QueuedWorkerInvocation::SaveSnapshot))
        {
            self.push_front(QueuedWorkerInvocation::SaveSnapshot);
        }
    }

    /// Removes the queued guest snapshot: a snapshot taken meanwhile covers its due point.
    pub fn remove_snapshot(&mut self) {
        self.work
            .retain(|work| !matches!(work, QueuedWorkerInvocation::SaveSnapshot));
    }

    /// Answers every residency wait: the loop published a residency.
    pub fn answer_residency_waits(&mut self) {
        for sender in self.residency_waits.drain(..) {
            let _ = sender.send(Ok(()));
        }
    }

    /// Removes the work and the waits whose caller stopped waiting.
    pub fn prune_abandoned(&mut self) {
        self.work.retain(|work| !work.is_abandoned());
        self.residency_waits.retain(|sender| !sender.is_canceled());
    }

    pub fn is_empty(&self) -> bool {
        self.work.is_empty() && self.residency_waits.is_empty()
    }

    pub fn len(&self) -> usize {
        self.work.len() + self.residency_waits.len()
    }

    /// Fails all queued work and waits with `error`.
    pub fn fail_all(&mut self, error: &WorkerExecutorError) {
        for work in self.work.drain(..) {
            work.fail(error);
        }
        for sender in self.residency_waits.drain(..) {
            let _ = sender.send(Err(error.clone()));
        }
    }

    /// Resolves the readiness awaiters when the worker stops: with the startup failure if there is
    /// one, which also fails everything else, and otherwise with `Ok`, keeping everything else.
    pub fn resolve_readiness_awaiters(&mut self, startup_failure: Option<&WorkerExecutorError>) {
        self.prune_abandoned();
        if let Some(error) = startup_failure {
            self.fail_all(error);
            return;
        }
        for work in std::mem::take(&mut self.work) {
            match work {
                QueuedWorkerInvocation::AwaitReadyToProcessCommands { sender } => {
                    let _ = sender.send(Ok(()));
                }
                other => self.work.push_back(other),
            }
        }
    }
}
