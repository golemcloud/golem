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

use golem_common::SafeDisplay;
use golem_component_compilation_service::config::{ServerConfig, make_config_loader};
use golem_service_support::config::LoadOrDump;
use golem_service_support::tracing::init_tracing_with_default_env_filter;
use prometheus::Registry;
use tokio::runtime::Handle;
use tokio::task::JoinSet;
use tracing::info;

pub fn main() -> anyhow::Result<()> {
    let config = match make_config_loader().load_or_dump_config()? {
        LoadOrDump::Loaded(config) => config,
        LoadOrDump::Dumped => return Ok(()),
    };

    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("Failed to install crypto provider");

    init_tracing_with_default_env_filter(&config.tracing);
    info!("Using configuration:\n{}", config.to_safe_string_indented());

    let prometheus = golem_component_compilation_service::metrics::register_all();

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async_main(config, prometheus))
}

async fn async_main(config: ServerConfig, prometheus: Registry) -> anyhow::Result<()> {
    let mut join_set = JoinSet::new();
    golem_service_base::observability::install_runtime_metrics(
        Handle::current(),
        prometheus.clone(),
        config.runtime_metrics_sampling_interval,
        &mut join_set,
    );
    golem_component_compilation_service::run(config, prometheus, &mut join_set).await?;

    while let Some(res) = join_set.join_next().await {
        res??
    }
    Ok(())
}
