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

use std::future::Future;

pub mod account;
pub mod account_resource_override;
pub mod account_tree_cache;
pub mod account_usage;
pub mod agent_secret;
pub mod application;
pub mod audit_sink;
pub mod auth;
pub mod builtin_artifact;
pub mod builtin_plugin_provisioner;
pub mod builtin_tool_provisioner;
pub mod card;
pub mod card_store;
pub mod card_token;
pub mod component;
pub mod component_compilation;
pub mod component_object_store;
pub mod component_resolver;
pub mod decision;
pub mod deployment;
pub mod domain_registration;
pub mod environment;
pub mod environment_plugin_grant;
pub mod environment_state;
pub mod environment_tool_grant;
pub mod environment_tool_middleware_grant;
pub mod http_api_deployment;
pub mod installation;
pub mod limit;
pub mod mcp_deployment;
pub mod mcp_import;
pub mod mcp_oauth;
pub mod native_tool_catalog;
pub mod oauth2;
pub mod oauth2_github_client;
pub mod oauth_flow;
pub mod oauth_secret;
pub mod permission_share;
pub mod plan;
pub mod plugin_registration;
pub mod registry_change_notifier;
pub(crate) mod release_grant_lifecycle;
pub mod reports;
pub mod resource_definition;
pub mod retry_policy;
pub mod security_scheme;
pub mod token;
pub mod tool_middleware_release;
pub mod tool_release;
pub mod volume;

pub(crate) async fn capture_http_routing_epoch_before_snapshot<
    E,
    T,
    EpochFuture,
    Snapshot,
    SnapshotFuture,
>(
    epoch: EpochFuture,
    snapshot: Snapshot,
) -> Result<(Option<i64>, T), E>
where
    EpochFuture: Future<Output = Result<Option<i64>, E>>,
    Snapshot: FnOnce() -> SnapshotFuture,
    SnapshotFuture: Future<Output = Result<T, E>>,
{
    let epoch = epoch.await?;
    let snapshot = snapshot().await?;
    Ok((epoch, snapshot))
}

/// Run CPU-heavy work on the global Rayon pool, returning a Future
pub async fn run_cpu_bound_work<F, R>(f: F) -> R
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();

    rayon::spawn(move || {
        let result = f();
        // ignore error if receiver was dropped
        let _ = tx.send(result);
    });

    rx.await.expect("Rayon task panicked or channel closed")
}

#[cfg(test)]
mod http_routing_snapshot_tests {
    use super::capture_http_routing_epoch_before_snapshot;
    use std::sync::{Arc, Mutex};
    use test_r::test;

    #[test]
    async fn captures_epoch_before_reading_validation_snapshot() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let epoch_calls = calls.clone();
        let snapshot_calls = calls.clone();
        let (epoch, snapshot) = capture_http_routing_epoch_before_snapshot(
            async move {
                epoch_calls.lock().unwrap().push("epoch");
                Ok::<_, ()>(Some(41))
            },
            || async move {
                snapshot_calls.lock().unwrap().push("snapshot");
                Ok::<_, ()>("validated")
            },
        )
        .await
        .unwrap();

        assert_eq!(epoch, Some(41));
        assert_eq!(snapshot, "validated");
        assert_eq!(*calls.lock().unwrap(), ["epoch", "snapshot"]);
    }
}
