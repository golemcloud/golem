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

//! The recipes of the storage resources.

use super::*;
use golem_test_framework::components::rdb::docker_postgres::DockerPostgresRdb;
use pretty_assertions::assert_eq;
use test_r::{inherit_test_dep, test, test_dep, timeout};
use uuid::Uuid;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

#[test_dep(scope = Shared)]
async fn recipe_postgres() -> DockerPostgresRdb {
    DockerPostgresRdb::new(&Uuid::new_v4().to_string(), false).await
}

/// A key-value bucket and values, a blob container and values, a Postgres connection, a result
/// stream that gave its first batch, a committed transaction and a lazy array value come back as
/// replay makes them. The transaction is closed, so a recipe that reopens it records nothing, and
/// the lazy value keeps its two children, so a recipe that drops them differs.
#[test]
#[timeout("4m")]
async fn storage_resources_are_recreated_as_replay_reconstructs_them(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    recipe_postgres: &DockerPostgresRdb,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let holder = Holder::start(deps, &context, host_api_tests, "storage").await?;
    let held: Result<(), String> = holder
        .call(
            "hold_storage",
            data_value!(
                recipe_postgres.public_connection_string(),
                b"held value".to_vec()
            ),
        )
        .await?;
    assert_eq!(held, Ok(()));

    let observed = holder.observe().await?;

    for (recipe, count) in [
        ("wasi:keyvalue/bucket", 1),
        ("wasi:keyvalue/incoming-value", 1),
        ("wasi:keyvalue/outgoing-value", 1),
        ("wasi:blobstore/container", 1),
        ("wasi:blobstore/incoming-value", 1),
        ("wasi:blobstore/outgoing-value", 1),
        ("rdbms::postgres::db-connection", 1),
        ("rdbms::postgres::db-result-stream", 1),
        ("rdbms::postgres::db-transaction", 1),
        // The harness records every table entry, and the table keeps the two children of the
        // lazy array without guest handles.
        ("golem:rdbms/postgres.lazy-db-value", 3),
    ] {
        assert_eq!(
            observed.live_of(recipe).len(),
            count,
            "{count} {recipe} recorded"
        );
    }
    observed.assert_recreated_as_replayed();
    Ok(())
}
