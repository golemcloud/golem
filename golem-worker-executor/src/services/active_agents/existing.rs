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

use super::ActiveAgent;
use crate::services::oplog::OplogLifecycleGuard;
pub use crate::services::oplog::OplogOpenPurpose;
use crate::services::worker::WorkerDeletionGuard;
use crate::worker::{ExistingWorkerAcquisitionError, Worker};
use crate::workerctx::WorkerCtx;
use golem_common::model::AgentFingerprint;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::sync::Arc;
use tracing::Instrument;

const MAX_EXISTING_WORKER_ATTEMPTS: u8 = 3;

/// Readiness of a selected generation, independent of guest execution readiness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExistingWorkerReadiness {
    Unresolved,
    Ready,
    RetiredForSeal,
}

impl ExistingWorkerReadiness {
    pub fn of<Ctx: WorkerCtx>(worker: &Worker<Ctx>) -> Self {
        if !worker.is_resolved() {
            Self::Unresolved
        } else if worker.retired_for_seal() {
            Self::RetiredForSeal
        } else {
            Self::Ready
        }
    }
}

/// Result of resolving a selection. Only seal retirement permits reselection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExistingWorkerCheck {
    Ready,
    RetryAfterSeal,
}

/// Pins the cache entry and its primary generation across existing-only resolution.
pub struct ExistingWorkerSelection<Ctx: WorkerCtx> {
    pub active_agent: Arc<ActiveAgent<Ctx>>,
    worker: Arc<Worker<Ctx>>,
}

impl<Ctx: WorkerCtx> ExistingWorkerSelection<Ctx> {
    pub fn new(active_agent: Arc<ActiveAgent<Ctx>>) -> Self {
        let worker = active_agent.primary.clone();
        Self {
            active_agent,
            worker,
        }
    }

    pub fn worker(&self) -> &Arc<Worker<Ctx>> {
        &self.worker
    }

    pub fn readiness(&self) -> ExistingWorkerReadiness {
        ExistingWorkerReadiness::of(&self.worker)
    }

    /// Resolves this generation, not a later entry cached under the same agent id.
    /// A ready generation still requires the caller's fingerprint and ingress checks.
    pub async fn check(
        &self,
        expected_fingerprint: Option<AgentFingerprint>,
        purpose: OplogOpenPurpose,
    ) -> Result<ExistingWorkerCheck, WorkerExecutorError> {
        match self
            .worker
            .ensure_existing_with_purpose(expected_fingerprint, purpose)
            .in_current_span()
            .await
        {
            Ok(()) => Ok(ExistingWorkerCheck::Ready),
            Err(ExistingWorkerAcquisitionError::RetiredForSeal) => {
                Ok(ExistingWorkerCheck::RetryAfterSeal)
            }
            Err(ExistingWorkerAcquisitionError::Executor(error)) => Err(error),
        }
    }

    /// Joins an unresolved admission before sealed deletion restarts authority selection.
    /// Construction may need both preparation guards, so neither can remain held here.
    pub async fn join_for_deletion(
        &self,
        fingerprint: AgentFingerprint,
        lifecycle: OplogLifecycleGuard,
        gate: WorkerDeletionGuard,
    ) -> Result<(), WorkerExecutorError> {
        drop(gate);
        drop(lifecycle);
        self.check(Some(fingerprint), OplogOpenPurpose::Delete)
            .await
            .map(|_| ())
    }
}

/// Bounds reselection when sealing repeatedly retires selected generations.
#[derive(Default)]
pub struct ExistingWorkerRetries {
    attempts: u8,
}

impl ExistingWorkerRetries {
    pub fn begin_attempt(&mut self) -> Result<(), WorkerExecutorError> {
        if self.attempts == MAX_EXISTING_WORKER_ATTEMPTS {
            return Err(WorkerExecutorError::OplogUnavailable {
                details: "Worker generation was repeatedly evicted for oplog sealing".into(),
            });
        }
        self.attempts += 1;
        Ok(())
    }
}
