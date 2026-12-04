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

//! Routing and executor lifecycle helpers for tests that run several worker executors.

use anyhow::ensure;
use golem_common::model::RoutingTable;
use golem_test_framework::config::TestDependencies;
use golem_test_framework::dsl::{poll_until, within};
use std::time::Duration;

/// How often [`wait_for_routing`] reads the routing table.
const ROUTING_POLL: Duration = Duration::from_millis(50);

/// Reads the shard manager's routing table until it lists every executor of the cluster, by its
/// gRPC port, and no other pod, and returns that table. A hung read fails at `timeout` too.
pub async fn wait_for_routing(
    deps: &impl TestDependencies,
    timeout: Duration,
) -> anyhow::Result<RoutingTable> {
    let what = "every executor in the routing table";
    within(
        timeout,
        what,
        poll_until(timeout, ROUTING_POLL, what, || async {
            let table = deps.shard_manager().get_routing_table().await?;
            let executors = deps.worker_executor_cluster().to_vec();
            Ok(
                if table.all().len() == executors.len()
                    && executors.iter().all(|executor| {
                        table
                            .all()
                            .iter()
                            .any(|pod| pod.port == executor.grpc_port())
                    })
                {
                    Ok(table)
                } else {
                    Err(format!(
                        "{} pods for {} executors",
                        table.all().len(),
                        executors.len()
                    ))
                },
            )
        }),
    )
    .await?
}

/// Kills every executor of the cluster and waits at most `timeout` until each exit is reaped.
pub async fn kill_executors(deps: &impl TestDependencies, timeout: Duration) -> anyhow::Result<()> {
    let cluster = deps.worker_executor_cluster();
    cluster
        .kill_all_and_wait(tokio::time::Instant::now() + timeout)
        .await?;
    ensure!(cluster.all_reaped(), "executor exit was not confirmed");
    Ok(())
}

/// Starts every executor of the cluster again and waits until the routing table lists all of
/// them. The restart and the wait together take at most `timeout`.
pub async fn restart_executors(
    deps: &impl TestDependencies,
    timeout: Duration,
) -> anyhow::Result<RoutingTable> {
    within(timeout, "the executor restart", async {
        deps.worker_executor_cluster().restart_all().await;
        wait_for_routing(deps, timeout).await
    })
    .await?
}
