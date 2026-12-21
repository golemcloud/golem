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

use anyhow::Context;
use golem_common::SafeDisplay;
use golem_common::base_model::volume::{Volume, VolumeUpdate};
use golem_registry_service::api::make_open_api_service;
use golem_registry_service::bootstrap::Services;
use golem_registry_service::config::{RegistryServiceConfig, make_config_loader};
use golem_registry_service::{RegistryService, metrics};
use golem_service_base::config::BlobStorageConfig;
use golem_service_support::config::{DbConfig, LoadOrDump};
use golem_service_support::tracing::init_tracing_with_default_env_filter;
use opentelemetry_sdk::trace::SdkTracer;
use poem_openapi::types::Example;
use prometheus::Registry;
use std::panic;
use tokio::task::JoinSet;
use tracing::info;

fn main() -> anyhow::Result<()> {
    if std::env::args().any(|arg| arg == "--dump-openapi-yaml") {
        return tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?
            .block_on(dump_openapi_yaml());
    }

    let config = match make_config_loader().load_or_dump_config()? {
        LoadOrDump::Loaded(config) => config,
        LoadOrDump::Dumped => return Ok(()),
    };

    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("Failed to install crypto provider");

    let tracer = init_tracing_with_default_env_filter(&config.tracing);
    info!("Using configuration:\n{}", config.to_safe_string_indented());

    let prometheus = metrics::register_all();

    let num_cpus = std::thread::available_parallelism()?;

    // We don't want rayon to starve the tokio async pool from doing async work. Can allocate more cpus
    // to rayon if the cpu bound work is being to slow.
    rayon::ThreadPoolBuilder::new()
        .num_threads(num_cpus.get().div_ceil(2))
        .build_global()
        .unwrap();

    tokio::runtime::Builder::new_multi_thread()
        // Component metadata contains recursive schema graphs whose decoding can exceed
        // Tokio's 2 MiB default worker stack.
        .thread_stack_size(4 * 1024 * 1024)
        .enable_all()
        .build()?
        .block_on(async_main(config, prometheus, tracer))
}

/// Prints the OpenAPI spec. The services that build it keep their local data in a temporary
/// directory: the default paths are relative to the working directory, which may not hold them.
async fn dump_openapi_yaml() -> anyhow::Result<()> {
    let data = tempfile::tempdir()?;
    let mut config = RegistryServiceConfig::default();
    if let DbConfig::Sqlite(sqlite) = &mut config.db {
        sqlite.database = data
            .path()
            .join("golem_registry_service.db")
            .to_string_lossy()
            .into_owned();
    }
    if let BlobStorageConfig::LocalFileSystem(blob_storage) = &mut config.blob_storage {
        blob_storage.root = data.path().join("blob_storage");
    }
    let mut join_set = JoinSet::<anyhow::Result<()>>::new();
    let services = Services::new_without_component_builtins(&config, &mut join_set).await?;

    let open_api_service = make_open_api_service(&services);
    let mut spec: serde_yaml::Value = serde_yaml::from_str(&open_api_service.spec_yaml())?;
    join_set.shutdown().await;

    // Poem generates the response schema, but cannot set a media-type example for one operation.
    let response = spec["paths"]["/v1/volumes/{volume_id}"]["put"]["responses"]
        ["200"]["content"]["application/json; charset=utf-8"]
        .as_mapping_mut()
        .context("Missing JSON success response for update_volume")?;
    let update = VolumeUpdate::example();
    let mut example = serde_yaml::to_value(Volume::example())?;
    example["revision"] = serde_yaml::to_value(update.current_revision.next()?)?;
    example["config"] = serde_yaml::to_value(update.config)?;
    response.insert("example".into(), example);

    print!("{}", serde_yaml::to_string(&spec)?);
    Ok(())
}

async fn async_main(
    config: RegistryServiceConfig,
    prometheus_registry: Registry,
    tracer: Option<SdkTracer>,
) -> anyhow::Result<()> {
    let mut join_set = JoinSet::<anyhow::Result<()>>::new();
    golem_service_base::observability::install_runtime_metrics(
        tokio::runtime::Handle::current(),
        prometheus_registry.clone(),
        config.runtime_metrics_sampling_interval,
        &mut join_set,
    );
    let bootstrap = RegistryService::new(config, prometheus_registry);

    bootstrap.start(&mut join_set, tracer).await?;

    while let Some(res) = join_set.join_next().await {
        match res {
            Ok(Ok(())) => {}
            Ok(Err(err)) => Err(err)?,
            Err(err) if err.is_panic() => panic::resume_unwind(err.into_panic()),
            Err(err) => Err(err)?,
        }
    }

    Ok(())
}
