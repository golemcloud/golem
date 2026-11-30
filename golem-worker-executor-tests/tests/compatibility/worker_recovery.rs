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

use crate::Tracing;
use golem_common::model::AgentStatus;
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor_test_utils::{
    LastUniqueId, TestWorkerExecutor, WorkerExecutorTestDependencies,
};
use std::time::Duration;
use test_r::inherit_test_dep;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);

#[allow(dead_code)]
async fn wait_for_worker_recovery(
    executor: &TestWorkerExecutor,
    agent_id: &golem_common::model::OwnedAgentId,
) -> anyhow::Result<AgentStatus> {
    loop {
        let metadata = executor.get_worker_metadata(agent_id).await?;

        if metadata.pending_invocation_count == 0
            && (metadata.status == AgentStatus::Idle || metadata.status == AgentStatus::Failed)
        {
            break Ok(metadata.status);
        }

        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
