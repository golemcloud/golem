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

use golem_service_support::tracing::{TracingConfig, init_tracing_with_default_debug_env_filter};
use std::sync::Once;
use test_r::{sequential_suite, test_dep};

pub mod builtin_tools;
pub mod grpc;
pub mod repo;

test_r::enable!();

sequential_suite!(grpc);
sequential_suite!(repo);

#[derive(Debug)]
pub struct Tracing;

// The global subscriber can be installed only once per process, and a retry of a failed test
// creates its dependencies again in the same process.
static TRACING_INIT: Once = Once::new();

impl Tracing {
    pub fn init() -> Self {
        TRACING_INIT.call_once(|| {
            init_tracing_with_default_debug_env_filter(
                &TracingConfig::test_pretty_without_time("registry-service-integ-tests")
                    .with_env_overrides(),
            );
        });
        Self
    }
}

#[test_dep(scope = PerWorker)]
fn tracing() -> Tracing {
    Tracing::init()
}
