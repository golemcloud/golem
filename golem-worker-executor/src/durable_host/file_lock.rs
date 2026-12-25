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

//! `golem:file-lock`: locks on files shared by the Stores of an agent, which an embedded
//! database takes where it would take an operating-system lock. The owner's lock table
//! (`worker::file_locks`) holds them; each Store holds its locks in a [`FileLockHolder`] that
//! releases them when the Store ends.
//!
//! An acquire is one `ReadLocal` call: the live call waits in the table, bounded by
//! `file_lock_wait_timeout`, and a replayed call returns the recorded result without waiting. A
//! grant makes the Store a holder in both cases. A release records nothing: it has no result,
//! and the guest releases at the same points in every run.

use crate::durable_host::concurrent::{DurableCallSession, NotCancellable};
use crate::durable_host::p3::durable_worker_ctx;
use crate::durable_host::{DurabilityHost, DurableWorkerCtx};
use crate::preview2::golem::file_lock::locks::{Host, HostWithStore, LockError};
use crate::worker::file_locks::{FileLockHolder, FileLockOutcome, FileLockPath, FileLockRequest};
use crate::workerctx::WorkerCtx;
use golem_common::model::oplog::host_functions::GolemFileLockAcquire;
use golem_common::model::oplog::types::SerializableFileLockError;
use golem_common::model::oplog::{
    DurableFunctionType, HostRequestFileLockAcquire, HostResponseFileLockAcquire,
};
use wasmtime::component::{Accessor, HasSelf};

impl<Ctx: WorkerCtx> Host for DurableWorkerCtx<Ctx> {
    async fn release(&mut self, path: String) -> anyhow::Result<()> {
        self.observe_function_call("golem::file-lock::locks", "release");
        if let Some(holder) = &self.file_locks {
            holder.release(&self.file_lock_path(&path));
        }
        Ok(())
    }
}

impl<U: Send + 'static, Ctx: WorkerCtx> HostWithStore<U> for HasSelf<DurableWorkerCtx<Ctx>> {
    async fn acquire(
        store: &Accessor<U, Self>,
        path: String,
    ) -> anyhow::Result<Result<(), LockError>> {
        let lock_path = store.with(|mut access| {
            durable_worker_ctx::<Ctx, U>(access.data_mut()).file_lock_path(&path)
        });
        let response = DurableCallSession::<GolemFileLockAcquire, NotCancellable>::invoke_access(
            store,
            durable_worker_ctx::<Ctx, U>,
            HostRequestFileLockAcquire { path },
            DurableFunctionType::ReadLocal,
            async || {
                let (request, timeout) = store.with(|mut access| {
                    let ctx = durable_worker_ctx::<Ctx, U>(access.data_mut());
                    let timeout = ctx.state.config.limits.file_lock_wait_timeout;
                    (ctx.file_lock_holder().request(lock_path.clone()), timeout)
                });
                let outcome = match request {
                    FileLockRequest::Decided(outcome) => Some(outcome),
                    FileLockRequest::Waiting(wait) => {
                        tokio::time::timeout(timeout, wait.outcome()).await.ok()
                    }
                };
                let result = match outcome {
                    Some(FileLockOutcome::Granted) => Ok(()),
                    Some(FileLockOutcome::Cycle) => Err(SerializableFileLockError::Cycle),
                    None => Err(SerializableFileLockError::Timeout),
                };
                Ok::<_, anyhow::Error>(HostResponseFileLockAcquire { result })
            },
        )
        .await?;
        if response.result.is_ok() {
            store.with(|mut access| {
                durable_worker_ctx::<Ctx, U>(access.data_mut())
                    .file_lock_holder()
                    .restore(lock_path)
            });
        }
        Ok(response.result.map_err(|error| match error {
            SerializableFileLockError::Cycle => LockError::Cycle,
            SerializableFileLockError::Timeout => LockError::Timeout,
        }))
    }
}

impl<Ctx: WorkerCtx> DurableWorkerCtx<Ctx> {
    fn file_lock_path(&self, path: &str) -> FileLockPath {
        match self.filesystem_generation_handle.tool_view() {
            Some(view) => FileLockPath::in_view(path, view),
            None => FileLockPath::new(path),
        }
    }

    /// The Store's registration in the owner's lock table, made at its first acquire.
    fn file_lock_holder(&mut self) -> &FileLockHolder {
        let holder = match self.file_locks.take() {
            Some(holder) => holder,
            None => self.owner_execution.file_locks().holder(),
        };
        self.file_locks.insert(holder)
    }

    pub fn holds_file_lock(&self) -> bool {
        self.file_locks
            .as_ref()
            .is_some_and(|holder| holder.holds_any())
    }
}
