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

//! The footprint of archived agents in the primary database: on PostgreSQL with S3 blob storage,
//! an agent whose whole oplog is in the blob archive, and which the executor's cache dropped,
//! keeps no row, so the rows do not grow with the number of archived agents. An agent with a wake
//! that is still due, such as a scheduled invocation whose deadline has not passed, is not fully
//! archived: it keeps the scheduler row of that wake until the wake fires.

use crate::Tracing;
use crate::oplog_blob_archive::shared_bucket_s3;
use crate::persistent_storage::{PersistentStorage, row_counts, start_on_postgres};
use golem_common::model::agent::{AgentTypeName, ParsedAgentKey};
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::OplogIndex;
use golem_common::model::{AgentStatus, OwnedAgentId};
use golem_common::{agent_key, data_value};
use golem_service_base::config::BlobStorageConfig;
use golem_test_framework::components::rdb::docker_postgres::DockerPostgresRdb;
use golem_test_framework::dsl::{TestDsl, poll_until};
use golem_worker_executor::services::golem_config::OplogConfig;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, Teardown, TestContext, TestWorkerExecutor,
    WorkerExecutorTestDependencies,
};
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(#[tagged_as("durable_postgres")] Arc<PersistentStorage>);
inherit_test_dep!(
    #[tagged_as("agent_counters")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// How long an idle agent may take to move its whole oplog to the blob archive.
const ARCHIVE_TIMEOUT: Duration = Duration::from_secs(90);

/// How often the test counts the rows that name an agent while it waits for its archival.
const ARCHIVE_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// How long an agent may take to stop once it is idle.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// How long an unloaded agent stays in the executor's cache. Its oplog releases its rows when the
/// cache drops it.
const IDLE_AGENT_TTL: Duration = Duration::from_secs(2);

/// The page size of the listing of the archived agents.
const LISTING_PAGE: u64 = 100;

/// Archives an idle agent within seconds, through the compressed indexed level into the blob
/// level.
fn archiving_config() -> OplogConfig {
    OplogConfig {
        indexed_storage_layers: 2,
        blob_storage_layers: 1,
        archive_interval: Duration::from_secs(1),
        entry_count_limit: 5,
        ..Default::default()
    }
}

/// An archived agent that left the executor's cache keeps no row in PostgreSQL. Cold reads of
/// it write none, and it can be reactivated, archived again, deleted and created again with the
/// same ID.
#[test]
#[timeout("6m")]
#[tracing::instrument]
async fn archived_agents_keep_no_rows_in_postgres(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("durable_postgres")] storage: &Arc<PersistentStorage>,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let PersistentStorage::Postgres(server) = storage.as_ref() else {
        unreachable!("the durable_postgres dependency is PostgreSQL")
    };
    let context = TestContext::new(last_unique_id);
    let s3 = shared_bucket_s3().await;
    let s3_config = s3.config.clone();
    let executor = start_on_postgres(server, deps, &context, move |config| {
        config.oplog = archiving_config();
        config.blob_storage = BlobStorageConfig::S3(s3_config.clone());
        config.active_agents.ttl = IDLE_AGENT_TTL;
    })
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    // The rows do not grow with the number of archived agents.
    let first_batch = start_counters(&executor, &component, "first", 3).await?;
    for counter in &first_batch {
        wait_until_no_rows_name(server, &context, &counter.agent_id).await?;
    }
    let after_first_batch = row_counts(server, &context, None).await?;
    for table in ["kv_storage", "index_storage", "scheduled_actions"] {
        assert!(
            after_first_batch
                .keys()
                .any(|name| name.ends_with(&format!(".{table}"))),
            "the row counts cover {table}: {after_first_batch:?}"
        );
    }
    let second_batch = start_counters(&executor, &component, "second", 3).await?;
    for counter in &second_batch {
        wait_until_no_rows_name(server, &context, &counter.agent_id).await?;
    }
    assert_eq!(
        row_counts(server, &context, None).await?,
        after_first_batch,
        "three more archived agents added rows"
    );

    // Cold reads by ID, of the oplog and by listing, on an executor that never loaded the
    // agents, write nothing while it runs and nothing when it stops.
    let executor = executor.restart(Teardown::Shutdown).await?;
    let counters = first_batch.iter().chain(&second_batch).collect::<Vec<_>>();
    for counter in &counters {
        assert_eq!(
            executor
                .get_worker_metadata(&counter.agent_id)
                .await?
                .status,
            AgentStatus::Idle,
            "the cold status of {} is folded from its archived oplog",
            counter.agent_id
        );
        assert!(
            !executor
                .get_oplog(&counter.agent_id, OplogIndex::INITIAL)
                .await?
                .is_empty(),
            "the archived oplog of {} reads",
            counter.agent_id
        );
    }
    let listed = executor
        .agent_metadata_pages(
            &component.environment_id,
            &AgentTypeName("Counter".to_string()),
            None,
            LISTING_PAGE,
            true,
        )
        .await?
        .concat();
    assert_eq!(
        listed.len(),
        counters.len(),
        "every archived agent is listed"
    );
    assert_eq!(
        row_counts(server, &context, None).await?,
        after_first_batch,
        "a cold read wrote a row"
    );
    let executor = executor.restart(Teardown::Shutdown).await?;
    assert_eq!(
        row_counts(server, &context, None).await?,
        after_first_batch,
        "the executor that read the agents cold wrote a row when it stopped"
    );

    // A reactivated agent continues from its archived state, has rows while it is loaded, and
    // is archived again.
    let reactivated = &first_batch[0];
    assert_eq!(
        increment(&executor, &component, &reactivated.key).await?,
        reactivated.count + 1,
        "the reactivated agent continues from its archived count"
    );
    let rows_while_loaded = rows_naming(server, &context, &reactivated.agent_id).await?;
    assert!(
        rows_while_loaded
            .keys()
            .any(|name| name.ends_with(".index_storage")),
        "a loaded agent has oplog rows, which the row counts find: {rows_while_loaded:?}"
    );
    executor
        .stop_when_idle(&reactivated.agent_id, STOP_TIMEOUT)
        .await?;
    wait_until_no_rows_name(server, &context, &reactivated.agent_id).await?;

    // A deleted agent created again with the same ID is a new incarnation, which is archived too.
    let recreated = &first_batch[1];
    let old_fingerprint = executor
        .agent_fingerprint(&recreated.agent_id.agent_id)
        .await?;
    executor.delete_worker(&recreated.agent_id).await?;
    assert_eq!(
        executor
            .start_agent(&component.id, recreated.key.clone())
            .await?,
        recreated.agent_id
    );
    assert_ne!(
        executor
            .agent_fingerprint(&recreated.agent_id.agent_id)
            .await?,
        old_fingerprint,
        "the recreated agent is a new incarnation"
    );
    assert_eq!(
        increment(&executor, &component, &recreated.key).await?,
        1,
        "the recreated agent starts from nothing"
    );
    executor
        .stop_when_idle(&recreated.agent_id, STOP_TIMEOUT)
        .await?;
    wait_until_no_rows_name(server, &context, &recreated.agent_id).await?;
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(executor);
    assert_eq!(
        row_counts(server, &context, None).await?,
        after_first_batch,
        "the reactivated and recreated agents left rows after their archival"
    );
    Ok(())
}

/// A counter agent and the count its last increment returned.
struct Counter {
    key: ParsedAgentKey,
    agent_id: OwnedAgentId,
    count: u32,
}

/// Starts `n` counter agents named after `batch`, increments the `i`th one `i + 1` times, so that
/// each has its own count, and then stops each agent once it is idle.
async fn start_counters(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    batch: &str,
    n: u32,
) -> anyhow::Result<Vec<Counter>> {
    let mut counters = Vec::new();
    for i in 0..n {
        let key = agent_key!("Counter", format!("{batch}-{i}"));
        let agent_id = executor.start_agent(&component.id, key.clone()).await?;
        let mut count = 0;
        for _ in 0..=i {
            count = increment(executor, component, &key).await?;
        }
        executor.stop_when_idle(&agent_id, STOP_TIMEOUT).await?;
        counters.push(Counter {
            key,
            agent_id,
            count,
        });
    }
    Ok(counters)
}

async fn increment(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    key: &ParsedAgentKey,
) -> anyhow::Result<u32> {
    executor
        .invoke_and_await_agent(component, key, "increment", data_value!())
        .await?
        .into_typed::<u32>()
}

/// The tables that hold rows naming the agent, with their counts.
async fn rows_naming(
    server: &DockerPostgresRdb,
    context: &TestContext,
    agent_id: &OwnedAgentId,
) -> anyhow::Result<BTreeMap<String, i64>> {
    Ok(
        row_counts(server, context, Some(agent_id.agent_id.as_uuid()))
            .await?
            .into_iter()
            .filter(|(_, count)| *count > 0)
            .collect(),
    )
}

/// Waits until no row of the primary database names the agent: its oplog moved to the blob
/// archive, the archival removed its caches, and its oplog released its rows when the executor's
/// cache dropped the agent.
async fn wait_until_no_rows_name(
    server: &DockerPostgresRdb,
    context: &TestContext,
    agent_id: &OwnedAgentId,
) -> anyhow::Result<()> {
    poll_until(
        ARCHIVE_TIMEOUT,
        ARCHIVE_POLL_INTERVAL,
        format!("no row to name the archived agent {agent_id}"),
        || async {
            let rows = rows_naming(server, context, agent_id).await?;
            Ok(if rows.is_empty() {
                Ok(())
            } else {
                Err(format!("rows name it: {rows:?}"))
            })
        },
    )
    .await
}
