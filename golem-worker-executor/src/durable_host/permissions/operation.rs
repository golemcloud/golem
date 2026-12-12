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

//! The guest completion of a `golem:permissions` import that makes several durable calls in a
//! retained Store task. Exactly one completion marker is recorded, on the call whose result ends
//! the operation; every earlier call settles without a guest observation before the next call
//! starts.

use super::{DurableWorkerCtx, WorkerCtx, WorkerExecutorError};
use crate::durable_host::attribution::with_import_access;
use crate::durable_host::concurrent::CompletionDelivery;
use wasmtime::component::{Accessor, HasSelf};

/// The guest completion of the last durable call that an operation made. An operation that
/// fails hands it to [`Self::finish`], which suppresses it: the error traps the worker, so the
/// guest neither observed nor discarded the completion. Dropping it otherwise, as when the guest
/// drops the import while its retained call runs on, drops the inner completion, which records
/// the discard.
#[derive(Default)]
pub(super) struct OperationDelivery(Option<CompletionDelivery>);

impl OperationDelivery {
    /// Settles the completion of the operation's previous call without a guest observation: the
    /// operation goes on. Runs before the operation starts its next call.
    pub(super) fn settle(&mut self) -> Result<(), WorkerExecutorError> {
        match self.0.take() {
            Some(delivery) => delivery.settle_host_internal(),
            None => Ok(()),
        }
    }

    /// Keeps the completion of a call that ends the operation unless the operation goes on. The
    /// previous call's completion must be settled first; a kept completion is never replaced.
    pub(super) fn keep(&mut self, delivery: CompletionDelivery) -> Result<(), WorkerExecutorError> {
        if self.0.is_some() {
            delivery.suppress();
            return Err(WorkerExecutorError::runtime(
                "a permission operation kept a call's completion before it settled the previous one",
            ));
        }
        self.0 = Some(delivery);
        Ok(())
    }

    /// Ends the operation's durable calls. A failed operation suppresses the completion it kept.
    pub(super) fn finish<R>(mut self, outcome: anyhow::Result<R>) -> anyhow::Result<(R, Self)> {
        match outcome {
            Ok(result) => Ok((result, self)),
            Err(error) => {
                if let Some(delivery) = self.0.take() {
                    delivery.suppress();
                }
                Err(error)
            }
        }
    }

    /// Hands the operation's result, built by `construct` in a Store window, to the guest at the
    /// terminal of its last call. An operation that made no durable call returns at once.
    pub(super) async fn deliver<U, Ctx, R>(
        mut self,
        accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
        construct: impl FnOnce(&mut DurableWorkerCtx<Ctx>) -> anyhow::Result<R>,
    ) -> anyhow::Result<R>
    where
        U: Send + 'static,
        Ctx: WorkerCtx,
    {
        let construct = || with_import_access(accessor, |mut access| construct(access.get()));
        match self.0.take() {
            Some(delivery) => {
                delivery
                    .deliver_at_accessor_terminal_with_result(accessor, construct, Box::new(|_| {}))
                    .await
            }
            None => construct(),
        }
    }
}
