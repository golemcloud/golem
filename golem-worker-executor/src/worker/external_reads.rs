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

use crate::services::agent_filesystem::FilesystemGenerationHandle;
use std::sync::{Arc, Mutex};

/// Where the external file reads and listings of an agent run. They are not invocations: they are
/// not recorded, they run beside the invocations of the agent and beside each other, and they see
/// its files as they are, partial writes included.
///
/// They run on the caller's task against the filesystem generation that the invocation loop
/// publishes while the agent is resident and initialized. Without a published generation a
/// request waits in the worker queue until the loop publishes one.
#[derive(Default)]
pub struct ExternalReads {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// How many residencies were published, which numbers the next one.
    published: u64,
    residency: Residency,
}

#[derive(Default)]
enum Residency {
    #[default]
    NotResident,
    Resident(ResidentReads),
}

/// One published residency: the generation that reads and listings use while it lasts.
#[derive(Clone)]
pub struct ResidentReads {
    generation: FilesystemGenerationHandle,
    number: u64,
}

impl ResidentReads {
    pub fn generation(&self) -> &FilesystemGenerationHandle {
        &self.generation
    }
}

impl ExternalReads {
    /// The published residency, if the agent has one.
    pub fn resident(&self) -> Option<ResidentReads> {
        match &self.state.lock().unwrap().residency {
            Residency::Resident(reads) => Some(reads.clone()),
            Residency::NotResident => None,
        }
    }

    /// Publishes `generation` for reads and listings, unless a residency is already published.
    /// Returns whether it published.
    pub fn publish(&self, generation: FilesystemGenerationHandle) -> bool {
        let mut state = self.state.lock().unwrap();
        if matches!(state.residency, Residency::Resident(_)) {
            return false;
        }
        state.published += 1;
        state.residency = Residency::Resident(ResidentReads {
            generation,
            number: state.published,
        });
        true
    }

    /// Ends the published residency, if any. Reads that run against it keep their generation, which
    /// fails their later filesystem calls once it is sealed.
    pub fn end(&self) {
        self.state.lock().unwrap().residency = Residency::NotResident;
    }

    /// Whether `reads` is no longer the published residency.
    pub fn ended(&self, reads: &ResidentReads) -> bool {
        !matches!(
            &self.state.lock().unwrap().residency,
            Residency::Resident(current) if current.number == reads.number
        )
    }
}

/// Ends the published residency when dropped: the invocation loop holds one while a resident run
/// lasts, whichever way the run ends.
pub struct EndResidencyOnDrop(pub Arc<ExternalReads>);

impl Drop for EndResidencyOnDrop {
    fn drop(&mut self) {
        self.0.end();
    }
}
