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

//! A single-entry oplog read through the REST API refuses a `revisionScan` that is not in its
//! string form `<index>-<revision>`.

use golem_client::api::WorkerClient;
use golem_common::agent_key;
use golem_common::model::api::error_code;
use golem_common::model::oplog::OplogIndex;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use integration_tests::api_error::assert_api_error;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(EnvBasedTestDependencies);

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

    let result = client
        .get_oplog_entry(
            &agent_id.environment_id.0,
            &agent_id.agent_id.0,
            OplogIndex::INITIAL.as_u64(),
            None,
            None,
            None,
            Some("12"),
            None,
            None,
        )
        .await;

    assert_api_error(&result, 400, error_code::INVALID_OPLOG_QUERY_PARAMS);
    Ok(())
}
