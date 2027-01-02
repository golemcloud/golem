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

#![recursion_limit = "512"]

use clap_verbosity_flag::Verbosity;
use golem_service_support::tracing::directive;
use golem_service_support::tracing::directive::{debug, warn};
use shadow_rs::shadow;
use std::future::Future;
use std::io::Write;
use std::process::ExitCode;
use tracing_log::LogTracer;
use tracing_subscriber::filter::Directive;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::{EnvFilter, Layer};

pub mod agent_help_hints;
pub mod agent_id_display;
pub mod app;
pub mod args;
pub mod auth;
pub mod bridge_gen;
pub mod call_tree;
pub mod client;
pub mod command;
pub mod command_examples;
pub mod command_glossary;
pub mod command_handler;
pub mod command_table;
pub mod config;
pub mod context;
pub mod error;
pub mod fs;
pub mod fuzzy;
pub mod invocation_retry;
pub mod log;
pub mod model;
pub mod oplog_diff;
pub mod oplog_export;
pub mod package;
pub mod process;
pub mod sdk_overrides;
pub mod timeline;
pub mod toon;
pub mod validation;
pub mod versions;

#[cfg(test)]
test_r::enable!();

shadow!(build);

static APP_MANIFEST_JSON_SCHEMA: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../schema.golem.cloud/app/golem/",
    manifest_schema_version!(),
    "/golem.schema.json"
));

pub fn command_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|path| {
            path.file_stem()
                .map(|name| name.to_string_lossy().to_string())
        })
        .unwrap_or("golem-cli".to_string())
}

pub fn binary_path_to_string() -> anyhow::Result<String> {
    Ok(fs::path_to_str(&std::env::current_exe()?)?.to_string())
}

pub fn version() -> &'static str {
    if build::PKG_VERSION != "0.0.0" {
        build::PKG_VERSION
    } else {
        build::GIT_DESCRIBE_TAGS
    }
}

/// Environment variable holding extra `EnvFilter` directives (comma separated, e.g.
/// `golem_worker_executor::durable_host=debug`) appended to the verbosity-derived log filter.
/// It only raises or lowers the named targets; the default level still comes from the
/// verbosity flags.
pub const LOG_FILTER_ENV_VAR: &str = "GOLEM_LOG_FILTER";

pub fn init_tracing(verbosity: Verbosity, pretty_mode: bool) {
    let mut layers = vec![golem_service_support::tracing::propagation_layer().boxed()];
    if let Some(level) = verbosity.tracing_level() {
        let subscriber = tracing_subscriber::fmt::layer();

        let mut filter = EnvFilter::builder().parse_lossy(level.as_str());
        for directive in directive::default_deps() {
            filter = filter.add_directive(directive);
        }
        filter = filter.add_directive(warn("opentelemetry_sdk"));
        filter = filter.add_directive(warn("opentelemetry"));
        filter = filter.add_directive(warn("poem"));
        // rmcp traces each request of `golem mcp serve` with its arguments, which can be data of
        // an agent.
        filter = filter.add_directive(warn("rmcp"));
        filter = filter.add_directive(
            // Special case: only show sqlx debug logs on TRACE level
            if level == tracing::Level::TRACE {
                debug("sqlx")
            } else {
                warn("sqlx")
            },
        );
        if let Ok(extra) = std::env::var(LOG_FILTER_ENV_VAR) {
            for directive in extra.split(',').map(str::trim).filter(|d| !d.is_empty()) {
                match directive.parse::<Directive>() {
                    Ok(directive) => filter = filter.add_directive(directive),
                    Err(err) => {
                        let _ = writeln!(
                            log::tracing_writer(),
                            "Ignoring invalid {LOG_FILTER_ENV_VAR} directive '{directive}': {err}"
                        );
                    }
                }
            }
        }

        if pretty_mode {
            let subscriber = subscriber
                .pretty()
                .with_writer(log::tracing_writer)
                .with_filter(filter)
                .boxed();

            layers.push(subscriber);
        } else {
            let subscriber = subscriber
                .with_writer(log::tracing_writer)
                .with_filter(filter)
                .boxed();

            layers.push(subscriber);
        };
    }
    tracing::subscriber::set_global_default(tracing_subscriber::registry().with(layers))
        .expect("setting default subscriber failed");
    LogTracer::init().expect("failed to initialize log tracer");
}

pub fn main_wrapper<F>(golem_main: impl FnOnce() -> F) -> ExitCode
where
    F: Future<Output = ExitCode>,
{
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("Failed to build tokio runtime")
        .block_on(golem_main())
}
