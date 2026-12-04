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
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor::metrics::storage::{
    STORAGE_BYTES_WRITTEN_TOTAL, STORAGE_OBJECTS_WRITTEN_TOTAL, STORAGE_TYPE_OPLOG,
};
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, WorkerExecutorTestDependencies,
};
use test_r::{inherit_test_dep, test};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// The executor-wide oplog write counters.
#[derive(Debug, Clone, Copy)]
struct OplogWritten {
    bytes: f64,
    objects: f64,
}

impl OplogWritten {
    fn read() -> Self {
        Self {
            bytes: STORAGE_BYTES_WRITTEN_TOTAL
                .with_label_values(&[STORAGE_TYPE_OPLOG])
                .get(),
            objects: STORAGE_OBJECTS_WRITTEN_TOTAL
                .with_label_values(&[STORAGE_TYPE_OPLOG])
                .get(),
        }
    }
}

#[test]
#[tracing::instrument]
async fn worker_invocation_increments_oplog_bytes_written_metric(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, host_api_tests).await?;
    let agent_id = agent_key!("BlobStore", "oplog-metrics-test-1");
    let container_name = format!("{}-oplog-metrics-container", component.id);

    let before = OplogWritten::read();

    // Invoke a worker — each invocation writes oplog entries (Create + invocation entries)
    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "create_container",
            data_value!(container_name),
        )
        .await?;

    drop(executor);

    let after = OplogWritten::read();

    assert!(
        after.bytes > before.bytes,
        "oplog bytes_written should have increased: before={}, after={}",
        before.bytes,
        after.bytes
    );
    assert!(
        after.objects > before.objects,
        "oplog objects_written should have increased: before={}, after={}",
        before.objects,
        after.objects
    );

    Ok(())
}
