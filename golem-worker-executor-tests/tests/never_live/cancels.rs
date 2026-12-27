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

//! The invocation-handle cancel of a never-live fork (`agent-rpc-rust`): it sends no remote
//! cancel.

use super::{assert_successes, marked_update, tip};
use crate::Tracing;
use async_trait::async_trait;
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    InvocationHandleOperation, InvocationHandleSuccess,
};
use golem_common::base_model::InvocationAncestors;
use golem_common::model::caller::Caller;
use golem_common::model::oplog::PublicOplogEntry;
use golem_common::model::{OplogIndex, OwnedInvocationId};
use golem_common::{agent_key, data_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::auth::AuthCtx;
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor::services::rpc::Rpc;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, RpcDecorator, TestContext, TestExecutorOverrides,
    WorkerExecutorTestDependencies,
};
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::watch;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("agent_rpc_rust")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// Counts the invocation-handle cancellations that reach the executor's RPC service.
struct CountingCancels(watch::Sender<usize>);

#[async_trait]
impl RpcDecorator for CountingCancels {
    async fn invocation_handle(
        &self,
        inner: &dyn Rpc,
        invocation_id: &OwnedInvocationId,
        caller: &Caller,
        ancestors: &InvocationAncestors,
        operation: InvocationHandleOperation,
        auth: &AuthCtx,
        known_contract: Option<[u8; 32]>,
    ) -> Result<InvocationHandleSuccess, WorkerExecutorError> {
        if operation == InvocationHandleOperation::Cancel {
            self.0.send_modify(|count| *count += 1);
        }
        inner
            .invocation_handle(
                invocation_id,
                caller,
                ancestors,
                operation,
                auth,
                known_contract,
            )
            .await
    }
}

/// A source schedules an invocation and cancels it through its invocation handle. A never-live
/// fork cut after the `Start` of the cancel, so that the cancel is incomplete, and one cut after
/// its `End`, each write one `SuccessfulUpdate` and send no remote cancel. The control is the
/// unmarked twin of the incomplete cut: it repairs the cancel, which reaches the RPC service again.
#[test]
#[timeout("4m")]
async fn the_invocation_cancel_of_a_never_live_fork_sends_no_remote_cancel(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let (cancels, mut cancelled) = watch::channel(0usize);
    let executor = crate::fork::start_with_local_resume_and(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_rpc: Some(Arc::new(CountingCancels(cancels)).wrap_rpc()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let agent = agent_key!("ScheduledInvocationClient", "never-live-cancel");
    let source_id = executor.start_agent(&component.id, agent.clone()).await?;
    let due = jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1);
    executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "schedule_at",
            data_value!(
                "never-live-cancel-server".to_string(),
                due.as_second() as u64,
                0u32
            ),
        )
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent, "cancel_scheduled", data_value!())
        .await?;
    let incomplete = executor
        .get_oplog(&source_id, OplogIndex::INITIAL)
        .await?
        .iter()
        .find(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(start)
                if start.function_name == "golem::rpc::invocation::cancel")
        })
        .map(|entry| entry.oplog_index)
        .expect("the cancel has a Start");
    let complete = tip(&executor, &source_id).await?;
    let sent = *cancelled.borrow_and_update();
    assert_eq!(sent, 1, "the source cancels live");

    for cut in [incomplete, complete] {
        let (_, outcomes) = marked_update(&executor, &source_id, cut, component.revision).await?;
        assert_successes(&outcomes, 1);
        assert_eq!(*cancelled.borrow(), sent, "cut {cut}");
    }

    executor.fork_worker(&source_id, incomplete).await?;
    tokio::time::timeout(
        Duration::from_secs(60),
        cancelled.wait_for(|count| *count > sent),
    )
    .await
    .map_err(|_| anyhow::anyhow!("the unmarked twin did not repair its cancel"))??;
    Ok(())
}
