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

//! The read-only cache misses whose result a caller may cache, and whether each one ran
//! alongside a writer.
//!
//! On an agent that is not serial, a miss starts like any other invocation, so a writer can run
//! while it runs. The epoch alone cannot tell: a writer bumps it only when it records its result,
//! and the background work of a writer can still change the state after that. The result of a
//! miss is therefore cached only if the miss ran alone: no writer was in flight (started and not
//! settled) at any point while the miss ran, and no background work of a settled invocation was
//! alive at its start.
//!
//! The Store reports each start ([`ReadOnlyMisses::started`], [`ReadOnlyMisses::writer_started`])
//! from its own state, live and in replay, and the live result of a miss ends its window
//! ([`ReadOnlyMisses::ended`]) before the result is published. A caller that would cache the
//! result watches the miss from before its enqueue until it decided ([`MissWatch`]).

use golem_common::model::InvocationId;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// The misses that callers watch, by invocation ID.
#[derive(Debug, Default)]
pub struct ReadOnlyMisses {
    windows: Mutex<HashMap<InvocationId, Window>>,
}

#[derive(Debug)]
struct Window {
    watchers: usize,
    phase: MissPhase,
}

/// Where a watched miss is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MissPhase {
    /// It has not started.
    Queued,
    /// It runs. `overlapped` says whether a writer or background work ran alongside it so far.
    Running { overlapped: bool },
    /// It recorded its result.
    Ended { overlapped: bool },
}

impl ReadOnlyMisses {
    /// Watches the miss `id`, which the caller enqueues next.
    pub fn watch(self: &Arc<Self>, id: InvocationId) -> MissWatch {
        self.windows
            .lock()
            .unwrap()
            .entry(id)
            .or_insert(Window {
                watchers: 0,
                phase: MissPhase::Queued,
            })
            .watchers += 1;
        MissWatch {
            misses: self.clone(),
            id,
        }
    }

    /// The read-only invocation `id` started. `overlapped` says whether a writer was in flight or
    /// background work of a settled invocation was alive at its start. A start after a
    /// reconstruction keeps an overlap seen before it.
    pub fn started(&self, id: &InvocationId, overlapped: bool) {
        if let Some(window) = self.windows.lock().unwrap().get_mut(id) {
            window.phase = match window.phase {
                MissPhase::Queued => MissPhase::Running { overlapped },
                MissPhase::Running { overlapped: before } => MissPhase::Running {
                    overlapped: before || overlapped,
                },
                ended @ MissPhase::Ended { .. } => ended,
            };
        }
    }

    /// A writer started: every running miss ran alongside it.
    pub fn writer_started(&self) {
        for window in self.windows.lock().unwrap().values_mut() {
            if let MissPhase::Running { overlapped } = &mut window.phase {
                *overlapped = true;
            }
        }
    }

    /// The invocation `id` recorded its result live.
    pub fn ended(&self, id: &InvocationId) {
        if let Some(window) = self.windows.lock().unwrap().get_mut(id)
            && let MissPhase::Running { overlapped } = window.phase
        {
            window.phase = MissPhase::Ended { overlapped };
        }
    }
}

/// A caller's watch of one miss, from before its enqueue until the caller decided whether to
/// cache its result.
#[derive(Debug)]
pub struct MissWatch {
    misses: Arc<ReadOnlyMisses>,
    id: InvocationId,
}

impl MissWatch {
    /// Whether the miss recorded its result live and ran alone, so its result may be cached.
    pub fn ran_alone(&self) -> bool {
        self.misses
            .windows
            .lock()
            .unwrap()
            .get(&self.id)
            .is_some_and(|window| window.phase == MissPhase::Ended { overlapped: false })
    }
}

impl Drop for MissWatch {
    fn drop(&mut self) {
        let mut windows = self.misses.windows.lock().unwrap();
        if let Some(window) = windows.get_mut(&self.id) {
            window.watchers -= 1;
            if window.watchers == 0 {
                windows.remove(&self.id);
            }
        }
    }
}
