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

//! A single-entry oplog read through the REST API continues a revision scan from the
//! `revisionScan` that an earlier read gave, in the form that the published schema serializes.

use golem_client::api::{WorkerClient, WorkerClientLive, WorkerError};
use golem_client::model::PublicOplogEntryRead;
use golem_common::model::agent::OwnedAgentId;
use golem_common::model::api::error_code;
use golem_common::model::oplog::{OplogIndex, OplogRevisionScan};
use golem_common::{agent_key, data_value};
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use integration_tests::api_error::assert_api_error;
use integration_tests::executor_storage::{
    executor_key_value_storage, status_namespace, wait_for_stored_status,
};
use pretty_assertions::assert_eq;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(EnvBasedTestDependencies);

/// The entry allowance of every read. Each read scans this many entries before the entry, so a
/// read of a later entry stops before it.
const SCAN_ENTRIES: u64 = 2;
/// The time allowance of every read. It is large, so that only the entry allowance stops a read.
const SCAN_MILLIS: u64 = 60_000;
/// The invocations that give the oplog entries to scan.
const INVOCATIONS: usize = 3;

/// One read of the entry at `oplog_index`, without its component revision, so that the server
/// scans the oplog before it within [`SCAN_ENTRIES`].
async fn read_entry(
    client: &WorkerClientLive,
    agent_id: &OwnedAgentId,
    oplog_index: OplogIndex,
    revision_scan: Option<&str>,
) -> Result<PublicOplogEntryRead, golem_client::Error<WorkerError>> {
    client
        .get_oplog_entry(
            &agent_id.environment_id.0,
            &agent_id.agent_id.0,
            oplog_index.as_u64(),
            None,
            None,
            None,
            revision_scan,
            Some(SCAN_ENTRIES),
            Some(SCAN_MILLIS),
        )
        .await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_read_with_the_revision_scan_of_an_earlier_read_continues_the_scan(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .unique()
        .store()
        .await?;
    let agent = agent_key!("Counter", "revision-scan");
    let agent_id = user.start_agent(&component.id, agent.clone()).await?;
    for _ in 0..INVOCATIONS {
        user.invoke_and_await_agent(&component, &agent, "increment", data_value!())
            .await?;
    }
    let oplog = user.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
    let target = oplog.last().expect("the oplog has entries").clone();

    // Without a stored status, the read of an entry after `Create` scans the oplog before it for
    // the component revision. The status is removed after the executors stored it for the last
    // entry, so that they do not store it again.
    let storage = executor_key_value_storage(deps).await?;
    let fingerprint = user.get_worker_metadata(&agent_id).await?.fingerprint;
    wait_for_stored_status(&storage, &agent_id, fingerprint, target.oplog_index).await?;
    let namespace = status_namespace(&agent_id, fingerprint);
    let keys = storage
        .keys("test", "remove_stored_status", namespace.clone())
        .await?;
    storage
        .del_many("test", "remove_stored_status", namespace, keys.into())
        .await?;

    let client = user
        .deps
        .worker_service()
        .worker_http_client(&user.token)
        .await;

    // Each read continues from the point of the read before it, so the stopping points advance
    // by the allowance: the scan reads every entry before the target once, in order, and then
    // the read gives the target.
    let mut read = read_entry(&client, &agent_id, target.oplog_index, None).await?;
    assert!(
        read.entry.is_none() && read.scan.exhausted,
        "the first read stops at its allowance: {read:?}"
    );
    let mut points = vec![read.revision_scan];
    while read.entry.is_none() {
        let point = read.revision_scan;
        read = read_entry(
            &client,
            &agent_id,
            target.oplog_index,
            Some(&point.to_string()),
        )
        .await?;
        points.push(read.revision_scan);
        assert!(
            points.len() as u64 <= target.oplog_index.as_u64(),
            "the scan does not advance: {points:?}"
        );
    }
    let expected_points = (1..)
        .map(|step| OplogIndex::from_u64(1 + step * SCAN_ENTRIES))
        .take_while(|next| *next < target.oplog_index)
        .collect::<Vec<_>>();
    assert_eq!(
        points
            .iter()
            .take(points.len() - 1)
            .map(|point: &OplogRevisionScan| point.next_oplog_index)
            .collect::<Vec<_>>(),
        expected_points,
        "each read continues where the read before it stopped"
    );
    assert_eq!(read.entry, Some(target));
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn a_read_with_an_invalid_revision_scan_is_refused(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .unique()
        .store()
        .await?;
    let agent_id = user
        .start_agent(
            &component.id,
            agent_key!("Counter", "invalid-revision-scan"),
        )
        .await?;
    let client = user
        .deps
        .worker_service()
        .worker_http_client(&user.token)
        .await;

    let result = read_entry(&client, &agent_id, OplogIndex::INITIAL, Some("12")).await;

    assert_api_error(&result, 400, error_code::INVALID_OPLOG_QUERY_PARAMS);
    Ok(())
}
