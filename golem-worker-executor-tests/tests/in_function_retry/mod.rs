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

use golem_common::model::oplog::{OplogIndex, PublicOplogEntry};
use golem_common::model::{OwnedAgentId, RetryConfig};
use golem_test_framework::dsl::TestDsl;
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::golem_config::GolemConfig;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestExecutorOverrides, WorkerExecutorTestDependencies,
};
use std::sync::Arc;
use std::time::Duration;
use test_r::{inherit_test_dep, timeout_suite};

use crate::Tracing;

pub mod host_services;
pub mod http_request;
pub mod http_servers;
pub mod http_streams;
pub mod p3;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("http_tests")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_rpc_rust")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

// Default per-test timeouts for retry submodules. `timeout_suite!` matches
// tests by module-path prefix, so these apply to tests within each named
// submodule and its descendants.
timeout_suite!(host_services, "2 minutes");
timeout_suite!(http_request, "2 minutes");
timeout_suite!(http_streams, "2 minutes");
timeout_suite!(p3, "2 minutes");

/// The number of oplog `Error` entries whose error message contains `substring`.
pub(crate) async fn count_oplog_errors_containing(
    executor: &impl TestDsl,
    worker_id: &OwnedAgentId,
    substring: &str,
) -> anyhow::Result<usize> {
    let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    Ok(oplog.count_of(
        |entry| matches!(entry, PublicOplogEntry::Error(params) if params.error.contains(substring)),
    ))
}

/// The executor's retry policy and the longest delay it waits inline, inside the failing host
/// call, before it falls back to a trap and a replay. Every test uses no jitter.
#[derive(Clone, Copy, Debug)]
pub(crate) struct InlineRetry {
    pub(crate) max_attempts: u32,
    pub(crate) min_delay: Duration,
    pub(crate) max_delay: Duration,
    pub(crate) multiplier: f64,
    pub(crate) max_in_function_delay: Duration,
}

impl InlineRetry {
    /// Five attempts, 1 ms to 5 ms apart, all inline.
    pub(crate) const FAST: Self = Self {
        max_attempts: 5,
        min_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(5),
        multiplier: 1.0,
        max_in_function_delay: Duration::from_secs(1),
    };

    pub(crate) fn configure(self, config: &mut GolemConfig) {
        config.retry = RetryConfig {
            max_attempts: self.max_attempts,
            min_delay: self.min_delay,
            max_delay: self.max_delay,
            multiplier: self.multiplier,
            max_jitter_factor: None,
        };
        config.max_in_function_retry_delay = self.max_in_function_delay;
    }

    /// Executor overrides that only configure this retry policy.
    pub(crate) fn overrides(self) -> TestExecutorOverrides {
        TestExecutorOverrides {
            configure: Some(Arc::new(move |config| self.configure(config))),
            ..TestExecutorOverrides::default()
        }
    }
}
