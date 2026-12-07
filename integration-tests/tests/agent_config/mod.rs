// Copyright 2024-2025 Golem Cloud
//
// Licensed under the Golem Source License v1.0 (the "License");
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

mod context;
mod local_agent_config;
mod rpc;
mod shared_agent_config;
mod ts_optional_group_agent_config;

use crate::Tracing;
use context::{RustTestContext, TestContext, TsTestContext};
use golem_test_framework::config::EnvBasedTestDependencies;
use std::sync::Arc;
use test_r::{inherit_test_dep, test_dep};

inherit_test_dep!(Tracing);
inherit_test_dep!(EnvBasedTestDependencies);

#[test_dep(scope = PerWorker, tagged_as = "ts")]
fn test_context_ts() -> Arc<dyn TestContext> {
    Arc::new(TsTestContext)
}

#[test_dep(scope = PerWorker, tagged_as = "rust")]
fn test_context_rust() -> Arc<dyn TestContext> {
    Arc::new(RustTestContext)
}
