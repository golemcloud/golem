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
//! `revisionScan` that an earlier read gave. The test stops and starts the worker executors, so it
//! has its own binary: no other test leaves agents that the executors recover at the start.

use golem_service_support::tracing::{TracingConfig, init_tracing_with_default_debug_env_filter};
use golem_test_framework::config::{
    DbType, EnvBasedTestDependencies, EnvBasedTestDependenciesConfig, TestDependencies,
};
use std::sync::Once;
use test_r::{define_matrix_dimension, test_dep};

test_r::enable!();

// Matrix dimension for the DB backend. The test declares `#[dimension(db)]` on its `deps`
// parameter, which gives one test per case, tagged `db_postgres` or `db_sqlite`.
define_matrix_dimension!(db: EnvBasedTestDependencies -> "postgres", "sqlite");

#[derive(Debug)]
pub struct Tracing;

// The global subscriber can be installed only once per process, and a retry of a failed test
// creates its dependencies again in the same process.
static TRACING_INIT: Once = Once::new();

#[cfg(unix)]
#[path = "platform/unix.rs"]
mod platform;
#[cfg(not(unix))]
#[path = "platform/non_unix.rs"]
mod platform;

impl Tracing {
    pub fn init() -> Self {
        TRACING_INIT.call_once(|| {
            platform::enable_stack_overflow_backtrace();
            init_tracing_with_default_debug_env_filter(
                &TracingConfig::test_pretty_without_time("integration-tests").with_env_overrides(),
            );
        });
        Self
    }
}

#[test_dep]
pub fn tracing() -> Tracing {
    Tracing::init()
}

/// The dependencies of the test, with one worker executor on the `db_type` database.
async fn deps_for(db_type: DbType) -> EnvBasedTestDependencies {
    let deps = EnvBasedTestDependencies::new(EnvBasedTestDependenciesConfig {
        worker_executor_cluster_size: 1,
        db_type,
        ..EnvBasedTestDependenciesConfig::new()
    })
    .await
    .expect("Failed constructing test dependencies");

    deps.redis_monitor().assert_valid();

    deps
}

#[test_dep]
pub async fn create_deps(_tracing: &Tracing) -> EnvBasedTestDependencies {
    deps_for(DbType::Postgres).await
}

#[test_dep(tagged_as = "postgres")]
pub async fn create_deps_postgres(_tracing: &Tracing) -> EnvBasedTestDependencies {
    deps_for(DbType::Postgres).await
}

#[test_dep(tagged_as = "sqlite")]
pub async fn create_deps_sqlite(_tracing: &Tracing) -> EnvBasedTestDependencies {
    deps_for(DbType::Sqlite).await
}

/// The test stops and starts the worker executors that every test of the binary shares, so the
/// tests run one at a time.
#[test_r::sequential]
mod tests {
    use super::*;
    use futures::future::join_all;
    use golem_client::api::{WorkerClient, WorkerClientLive, WorkerError};
    use golem_client::model::PublicOplogEntryRead;
    use golem_common::model::oplog::{OplogIndex, OplogRevisionScan};
    use golem_common::model::{AgentFingerprint, AgentStatus, OwnedAgentId};
    use golem_common::{agent_key, data_value};
    use golem_test_framework::dsl::{TestDsl, TestDslExtended};
    use golem_worker_executor::storage::keyvalue::KeyValueStorageNamespace;
    use integration_tests::executor_storage::executor_key_value_storage;
    use pretty_assertions::assert_eq;
    use std::time::Duration;
    use test_r::{test, timeout};

    /// The entry allowance of each read. Each read scans this many entries before the entry, so
    /// a read of a later entry stops before it.
    const SCAN_ENTRIES: u64 = 2;
    /// The time allowance of each read. It is large, so that only the entry allowance stops a
    /// read.
    const SCAN_MILLIS: u64 = 60_000;
    /// The invocations that give the oplog entries that the reads scan.
    const SCANNED_INVOCATIONS: usize = 3;
    /// How long the test waits for the agent to become idle after its last invocation.
    const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

    /// Stops the worker executors, removes the status that they stored for the agent incarnation
    /// `fingerprint`, and starts the executors again. After the stop no executor writes the
    /// status, and a read of the oplog after the start does not load the agent.
    async fn restart_without_stored_status(
        deps: &EnvBasedTestDependencies,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
    ) -> anyhow::Result<()> {
        let storage = executor_key_value_storage(deps).await?;
        let cluster = deps.worker_executor_cluster();
        let started = cluster.started_indices().await;
        join_all(started.iter().map(|index| cluster.stop(*index))).await;
        let namespace = KeyValueStorageNamespace::AgentStatus {
            owned_agent_id: owned_agent_id.clone(),
            fingerprint,
        };
        let keys = storage
            .keys("test", "remove_stored_status", namespace.clone())
            .await?;
        anyhow::ensure!(!keys.is_empty(), "the executors stored no status");
        storage
            .del_many("test", "remove_stored_status", namespace, keys.into())
            .await?;
        drop(storage);
        join_all(started.iter().map(|index| cluster.start(*index))).await;
        Ok(())
    }

    /// One read of the entry at `oplog_index` through the REST API, without its component
    /// revision, so that the server scans the oplog before it within [`SCAN_ENTRIES`].
    async fn read_entry(
        client: &WorkerClientLive,
        owned_agent_id: &OwnedAgentId,
        oplog_index: OplogIndex,
        revision_scan: Option<&str>,
    ) -> Result<PublicOplogEntryRead, golem_client::Error<WorkerError>> {
        client
            .get_oplog_entry(
                &owned_agent_id.environment_id.0,
                &owned_agent_id.agent_id.0,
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

    /// A single-entry read through the REST API continues a revision scan from the
    /// `revisionScan` that the read before it gave. The executors are restarted without the
    /// stored status of the agent, so each read scans the oplog for the component revision.
    #[test]
    #[tracing::instrument]
    #[timeout("4m")]
    async fn a_read_with_the_revision_scan_of_an_earlier_read_continues_the_scan(
        #[dimension(db)] deps: &EnvBasedTestDependencies,
        _tracing: &Tracing,
    ) -> anyhow::Result<()> {
        let user = deps.user().await?;
        let (_, env) = user.app_and_env().await?;
        let component = user
            .component(&env.id, "it_agent_counters_release")
            .name("it:agent-counters")
            .store()
            .await?;
        let parsed_agent_id = agent_key!("Counter", "revision-scan");
        let agent_id = user
            .start_agent(&component.id, parsed_agent_id.clone())
            .await?;
        for _ in 0..SCANNED_INVOCATIONS {
            user.invoke_and_await_agent(&component, &parsed_agent_id, "increment", data_value!())
                .await?;
        }
        // The result of an invocation returns before its settlement, and a running agent stays
        // in the recovery index, so that the executors load it again at their start and write
        // its status. An idle agent has its last entry and leaves the index.
        let fingerprint = user
            .wait_for_status(&agent_id, AgentStatus::Idle, IDLE_TIMEOUT)
            .await?
            .fingerprint;
        let oplog = user.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
        let target = oplog.last().expect("the oplog has entries").clone();

        restart_without_stored_status(deps, &agent_id, fingerprint).await?;

        let client = user
            .deps
            .worker_service()
            .worker_http_client(&user.token)
            .await;
        let mut read = read_entry(&client, &agent_id, target.oplog_index, None).await?;
        assert!(
            read.entry.is_none() && read.scan.exhausted,
            "the first read stops at its allowance: {read:?}"
        );
        let mut points: Vec<OplogRevisionScan> = vec![read.revision_scan];
        while read.entry.is_none() {
            let point = read.revision_scan.to_string();
            read = read_entry(&client, &agent_id, target.oplog_index, Some(&point)).await?;
            points.push(read.revision_scan);
            assert!(
                points.len() as u64 <= target.oplog_index.as_u64(),
                "the scan does not advance: {points:?}"
            );
        }

        // Each read continues where the read before it stopped, so the stopping points advance
        // by the allowance: the scan reads every entry before the target once, in order, and
        // then the read gives the target.
        let expected_points = (1..)
            .map(|step| OplogIndex::from_u64(1 + step * SCAN_ENTRIES))
            .take_while(|next| *next < target.oplog_index)
            .collect::<Vec<_>>();
        assert_eq!(
            points[..points.len() - 1]
                .iter()
                .map(|point| point.next_oplog_index)
                .collect::<Vec<_>>(),
            expected_points,
            "each read continues where the read before it stopped"
        );
        assert_eq!(read.entry, Some(target));
        Ok(())
    }
}
