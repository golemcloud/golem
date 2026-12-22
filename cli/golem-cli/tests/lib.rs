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

#![allow(clippy::print_stdout, clippy::print_stderr)]

use golem_cli::fs;
use golem_service_support::tracing::{TracingConfig, init_tracing_with_default_debug_env_filter};
use std::path::{Path, PathBuf};
use std::sync::{Once, OnceLock};
use test_r::{tag_suite, test_dep};

test_r::enable!();

mod app;
mod benchmark_analysis;
mod bridge_gen;
mod build_plan;
mod config_conformance;
#[cfg(unix)]
mod git_remote;
mod package;
mod version_source;

// Tag for the it-cli `bridge_gen` and `bridge_gen_rust` CI shards (see the it-cli matrix in
// ci.yaml); `bridge_gen::rust` is additionally tagged `bridge_gen_rust` in bridge_gen/mod.rs.
tag_suite!(bridge_gen, bridge_gen);

#[derive(Debug)]
pub struct Tracing;

static TRACING_INIT: Once = Once::new();

impl Tracing {
    pub fn init() -> Self {
        TRACING_INIT.call_once(|| {
            init_tracing_with_default_debug_env_filter(&TracingConfig::test(
                "golem-cli-integration-tests",
            ));
        });
        Self
    }
}

#[test_dep(scope = PerWorker)]
fn tracing() -> Tracing {
    Tracing::init()
}

static WORKSPACE_PATH: OnceLock<PathBuf> = OnceLock::new();

pub fn workspace_path() -> PathBuf {
    WORKSPACE_PATH
        .get_or_init(|| fs::normalize_path_lexically(&crate_path().join("../..")))
        .clone()
}

static CRATE_PATH: &str = env!("CARGO_MANIFEST_DIR");

pub fn crate_path() -> &'static Path {
    Path::new(CRATE_PATH)
}
