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

//! The creation record that an invocation's owner supplies at its acceptance: the entry that
//! accepts the invocation stores it, and the lookup returns it without starting the agent.

use crate::Tracing;
use crate::active_agents::{ComponentLoadGate, GatedComponentService};
use golem_common::base_model::InvocationCreationRecord;
use golem_common::model::oplog::{OplogEntry, OplogIndex};
use golem_common::model::{
    IdempotencyKey, InvocationId, InvocationRequestKey, OwnedAgentId, PromiseId,
};
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::{GATE_TIMEOUT, SETTLE_TIMEOUT, TestDsl, poll_until, within};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor_test_utils::creation_records::CreationRecordSupplier;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, Teardown, TestContext, TestExecutorOverrides,
    TestWorkerExecutor, WorkerExecutorTestDependencies, start_with_overrides,
};
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);

/// How long a test waits between two reads of the oplog.
const OPLOG_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// The invocation ID that the request with `key` for `method` of `agent` gets.
async fn invocation_id(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
    key: &IdempotencyKey,
    method: &str,
) -> anyhow::Result<InvocationId> {
    executor
        .finalized_invocation_key(
            &agent.agent_id,
            &InvocationRequestKey::external(executor.idempotency_scope(), Some(key)),
            method,
        )
        .await
}

/// The creation records in the acceptance entries of the invocation `id`, one per entry.
async fn stored_records(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
    id: InvocationId,
) -> Vec<Option<InvocationCreationRecord>> {
    executor
        .stored_oplog(&agent.agent_id)
        .await
        .into_iter()
        .filter_map(|entry| match entry {
            OplogEntry::PendingAgentInvocation {
                invocation_id,
                creation_record,
                ..
            } if invocation_id == id => Some(creation_record.map(|record| *record)),
            _ => None,
        })
        .collect()
}

/// One agent has a finished, a running and a pending invocation. Each keeps the record that its
/// acceptance stored, also when its request is repeated, and also after a restart, where the
/// lookup answers before the agent's component is loaded.
#[test]
#[timeout("4m")]
async fn pending_running_and_finished_invocations_keep_their_creation_records(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let supplier = Arc::new(CreationRecordSupplier::default());
    let component_load = Arc::new(ComponentLoadGate::new());
    let gate = component_load.clone();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_component_service: Some(Arc::new(move |inner| {
                Arc::new(GatedComponentService {
                    inner,
                    gate: gate.clone(),
                })
            })),
            ..Default::default()
        }
        .with_creation_records(&supplier),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_key = agent_key!("GolemHostApi", "creation-records");
    let agent = executor
        .start_agent(&component.id, agent_key.clone())
        .await?;

    let finished_key = IdempotencyKey::fresh();
    let release = executor
        .invoke_and_await_typed_with_key::<PromiseId>(
            &component,
            &agent_key,
            &finished_key,
            "create_promise",
            data_value!(),
        )
        .await?;
    let running_key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &agent_key,
            &running_key,
            "await_promise",
            data_value!(release.clone()),
        )
        .await?;
    let pending_key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &agent_key,
            &pending_key,
            "create_promise",
            data_value!(),
        )
        .await?;

    let finished = invocation_id(&executor, &agent, &finished_key, "create_promise").await?;
    let running = invocation_id(&executor, &agent, &running_key, "await_promise").await?;
    let pending = invocation_id(&executor, &agent, &pending_key, "create_promise").await?;
    let unknown = invocation_id(
        &executor,
        &agent,
        &IdempotencyKey::fresh(),
        "create_promise",
    )
    .await?;
    poll_until(
        SETTLE_TIMEOUT,
        OPLOG_POLL_INTERVAL,
        "the start of the invocation that awaits the promise",
        || async {
            let oplog = executor.get_oplog(&agent, OplogIndex::INITIAL).await?;
            Ok(if oplog.invocation(&running).started.is_empty() {
                Err("it is pending".to_string())
            } else {
                Ok(())
            })
        },
    )
    .await?;

    // The hook ran once for each invocation and the acceptance entry stores what it supplied.
    let mut records = Vec::new();
    for id in [finished, running, pending] {
        let supplied = supplier.supplied_for(&id);
        assert_eq!(supplied.len(), 1, "one hook run for {id}");
        let record = supplied.into_iter().next();
        assert_eq!(
            stored_records(&executor, &agent, id).await,
            std::slice::from_ref(&record)
        );
        assert_eq!(
            executor.invocation_creation_record(&agent, &id).await?,
            record
        );
        records.push((id, record));
    }
    assert_eq!(
        executor
            .invocation_creation_record(&agent, &unknown)
            .await?,
        None
    );

    // A repeated request finds the accepted invocation.
    executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_key,
            &finished_key,
            "create_promise",
            data_value!(),
        )
        .await?;
    executor
        .invoke_agent_with_key(
            &component,
            &agent_key,
            &running_key,
            "await_promise",
            data_value!(release.clone()),
        )
        .await?;
    executor
        .invoke_agent_with_key(
            &component,
            &agent_key,
            &pending_key,
            "create_promise",
            data_value!(),
        )
        .await?;
    for (id, record) in &records {
        assert_eq!(supplier.supplied_for(id).len(), 1, "no second run for {id}");
        assert_eq!(
            stored_records(&executor, &agent, *id).await,
            std::slice::from_ref(record)
        );
    }

    // The recovery of the agent waits in the load of its component, so no replayed host call ran.
    component_load.arm();
    let executor = executor.restart(Teardown::Drop).await?;
    within(
        GATE_TIMEOUT,
        "the recovery to load the component",
        component_load.entered(),
    )
    .await?;
    for (id, record) in &records {
        assert_eq!(
            &executor.invocation_creation_record(&agent, id).await?,
            record
        );
    }
    assert_eq!(
        executor
            .invocation_creation_record(&agent, &unknown)
            .await?,
        None
    );
    assert_eq!(
        executor.instance_load_count(&agent.agent_id),
        0,
        "the lookups must not start the agent"
    );
    component_load.release();

    executor
        .complete_promise(&context.default_environment_id, &release, vec![1])
        .await?;
    executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_key,
            &pending_key,
            "create_promise",
            data_value!(),
        )
        .await?;
    for (id, record) in &records {
        assert_eq!(
            supplier.supplied_for(id).len(),
            1,
            "recovery must not run the hook again for {id}"
        );
        assert_eq!(
            &executor.invocation_creation_record(&agent, id).await?,
            record
        );
    }
    Ok(())
}
