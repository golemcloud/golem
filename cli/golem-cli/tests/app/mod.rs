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

mod account;
mod agent_keys;
mod agent_log;
mod agents;

#[allow(clippy::module_inception)]
mod app;

mod build_and_deploy_all;
mod builtin_bash;
mod cards;
mod chunk_f_policy_boundary;
mod deploy_staging;
mod directory_source_ifs;
mod effect_http_router;
mod effect_source_conformance;
mod external_durable_streams;
mod go_agent_ops;
mod go_guest_streams;
mod go_http_router;
mod go_mcp_import;
mod go_native_tool;
mod go_principal;
mod go_tools;
mod incremental_build;
mod initial_cards;
mod invocations;
mod mcp_import;
// The platform TLS verifier honours SSL_CERT_FILE on Linux.
#[cfg(target_os = "linux")]
mod mcp_oauth;
mod mcp_serve;
mod moonbit_config;
mod moonbit_guest_streams;
mod moonbit_http_router;
mod moonbit_mcp_import;
mod moonbit_native_tool;
mod moonbit_reflection;
mod moonbit_tool_middleware;
mod multipart_snapshot;
mod oplog_export;
mod processor_package;
mod quantity_interop;
mod remote_releases;
mod rust_http_router;
mod rust_minimal_exports;
mod rust_refined_tool_args;
mod rust_streams;
mod rust_tool_middleware_refined_args;
mod scala_gol40_reflection_acceptance;
mod scala_guest_streams;
mod scala_http_router;
mod scala_sbt_mill;
mod scala_tool_middleware;
mod scala_tool_sources;
mod sdk_upsert_and_create;
mod secrets;
mod self_identity;
mod server_config;
#[cfg(unix)]
mod server_restart;
mod service_config_failure;
mod size_fixtures;
mod ssh;
mod volumes;
// The platform TLS verifier honours SSL_CERT_FILE on Linux.
#[cfg(target_os = "linux")]
mod tls_endpoint;
mod tool_http_routes;
mod tool_metadata_conformance;
mod tool_middleware;
mod tool_middleware_conformance;
mod trusted_ingress;
mod typescript_a2a_handler;
mod typescript_diagnostics;
mod typescript_guest_streams;
mod typescript_http_router;
mod typescript_native_source;
mod uuid_interop;

fn add_moonbit_local_dependency(ctx: &TestContext, module: &str, path: &str) {
    let manifest_path = ctx.cwd_path_join("moon.mod");
    let manifest = std::fs::read_to_string(&manifest_path).unwrap();
    std::fs::write(
        manifest_path,
        manifest.replacen("import {", &format!("import {{\n  \"{module}@0.0.1\","), 1),
    )
    .unwrap();
    let workspace_path = ctx.cwd_path_join("moon.work");
    let workspace = std::fs::read_to_string(&workspace_path).unwrap();
    let mut members: Vec<String> =
        serde_json::from_str(workspace.trim().strip_prefix("members = ").unwrap()).unwrap();
    members.push(path.to_string());
    std::fs::write(
        workspace_path,
        format!(
            "members = {}\n",
            serde_json::to_string_pretty(&members).unwrap()
        ),
    )
    .unwrap();
}

inherit_test_dep!(Tracing);

// Tags for the it-cli CI shards. They must live in the `app` module so the tag's module-path
// prefix resolves to `app::<module>`.
//
// The `agents` module is split further by per-test `#[tag(agents_guest_bridge)]` and
// `#[tag(agents_streaming)]` attributes; the `agents` CI shard skips those two tags.
tag_suite!(agents, agents);
tag_suite!(agent_keys, agents);
// Native guest bridge suites run in `agents_guest_bridge`; other tagged app suites run in
// `deploy`.
// The untagged remainder (`:tag:`) is the `core` shard, which is only `app::app`.
tag_suite!(effect_source_conformance, agents_guest_bridge_sources);
tag_suite!(mcp_import, agents_guest_bridge_sources);
tag_suite!(mcp_oauth, agents_guest_bridge_sources);
tag_suite!(moonbit_guest_streams, agents_guest_bridge_sources);
tag_suite!(moonbit_mcp_import, agents_guest_bridge_sources);
tag_suite!(moonbit_native_tool, agents_guest_bridge_sources);
tag_suite!(scala_guest_streams, agents_guest_bridge_sources);
tag_suite!(
    scala_gol40_reflection_acceptance,
    agents_guest_bridge_sources
);
tag_suite!(scala_http_router, agents_guest_bridge_sources);
tag_suite!(scala_tool_sources, agents_guest_bridge_sources);
tag_suite!(quantity_interop, agents_guest_bridge_sources);
tag_suite!(uuid_interop, agents_guest_bridge_sources);
tag_suite!(account, deploy);
tag_suite!(build_and_deploy_all, deploy);
tag_suite!(size_fixtures, deploy);
tag_suite!(builtin_bash, deploy);
tag_suite!(cards, deploy);
tag_suite!(initial_cards, deploy);
tag_suite!(account, deploy_runtime);
tag_suite!(build_and_deploy_all, deploy_runtime);
tag_suite!(builtin_bash, deploy_runtime);
tag_suite!(cards, deploy_runtime);
tag_suite!(initial_cards, deploy_runtime);
tag_suite!(secrets, deploy_runtime);
tag_suite!(self_identity, deploy_runtime);
tag_suite!(ssh, deploy_runtime);
tag_suite!(chunk_f_policy_boundary, deploy);
tag_suite!(deploy_staging, deploy);
// `mcp_serve` deploys the prebuilt agent-counters fixture, which only the `agents` shard restores.
tag_suite!(mcp_serve, agents);
// `processor_package` also deploys the prebuilt oplog-processor fixture, which the same shard restores.
tag_suite!(processor_package, agents);
tag_suite!(directory_source_ifs, deploy);
tag_suite!(effect_source_conformance, agents_guest_bridge);
tag_suite!(effect_http_router, deploy);
tag_suite!(external_durable_streams, agents);
tag_suite!(go_agent_ops, deploy);
tag_suite!(go_guest_streams, agents_guest_bridge);
tag_suite!(go_http_router, deploy);
tag_suite!(go_mcp_import, agents_guest_bridge);
tag_suite!(go_native_tool, agents_guest_bridge);
tag_suite!(go_principal, deploy);
tag_suite!(go_tools, agents_guest_bridge);
tag_suite!(mcp_import, agents_guest_bridge);
tag_suite!(mcp_oauth, agents_guest_bridge);
tag_suite!(moonbit_guest_streams, agents_guest_bridge);
tag_suite!(moonbit_http_router, deploy);
tag_suite!(moonbit_mcp_import, agents_guest_bridge);
tag_suite!(moonbit_native_tool, agents_guest_bridge);
tag_suite!(moonbit_reflection, deploy);
tag_suite!(moonbit_tool_middleware, deploy);
tag_suite!(multipart_snapshot, deploy);
tag_suite!(oplog_export, deploy);
tag_suite!(rust_http_router, agents_guest_bridge);
tag_suite!(rust_minimal_exports, deploy);
tag_suite!(rust_refined_tool_args, deploy);
tag_suite!(rust_streams, agents_guest_bridge);
tag_suite!(scala_guest_streams, agents_guest_bridge);
tag_suite!(scala_gol40_reflection_acceptance, agents_guest_bridge);
tag_suite!(scala_http_router, agents_guest_bridge);
tag_suite!(scala_tool_sources, agents_guest_bridge);
tag_suite!(scala_sbt_mill, deploy);
tag_suite!(scala_tool_middleware, deploy);
tag_suite!(sdk_upsert_and_create, deploy);
tag_suite!(secrets, deploy);
tag_suite!(self_identity, deploy);
tag_suite!(ssh, deploy);
tag_suite!(tls_endpoint, agents);
tag_suite!(tool_metadata_conformance, deploy);
tag_suite!(tool_middleware, deploy);
tag_suite!(tool_middleware_conformance, deploy);
tag_suite!(trusted_ingress, deploy);
tag_suite!(typescript_guest_streams, agents_guest_bridge);
tag_suite!(quantity_interop, agents_guest_bridge);
tag_suite!(uuid_interop, agents_guest_bridge);
tag_suite!(typescript_http_router, deploy);
tag_suite!(typescript_native_source, agents_guest_bridge);

use crate::{Tracing, crate_path, workspace_path};
use anyhow::Context;
use colored::Colorize;
use expectrl::{Eof, Expect};
use golem_cli::app::build::task_result_marker::{
    ExtractComponentMetadataMarkerHash, TaskResultMarker,
};
use golem_cli::app::edit;
use golem_cli::fs;
use golem_cli::model::app::extracted_component_metadata_path;
use golem_cli::sdk_overrides::sdk_overrides;
use golem_client::Security;
use golem_client::api::HealthCheckClient;
use golem_common::model::agent::ExtractedComponentMetadata;
use golem_common::model::component::ComponentName;
use golem_common::schema::agent::AgentTypeSchema;
use itertools::Itertools;
use lenient_bool::LenientBool;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{ExitStatus, Stdio};
use std::str::FromStr;
use std::thread::sleep;
use std::time::Duration;
use tempfile::TempDir;
use test_r::{inherit_test_dep, tag_suite};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tracing::info;
use url::Url;
use uuid::Uuid;

const GOLEM_CLI_TEST_BIN_PROFILE_ENV_VAR: &str = "GOLEM_CLI_TEST_BIN_PROFILE";

/// The failed checks of a scenario that reports all of them at its end.
struct Failures {
    scenario: &'static str,
    messages: Vec<String>,
}

impl Failures {
    fn new(scenario: &'static str) -> Self {
        Self {
            scenario,
            messages: Vec::new(),
        }
    }

    fn check(&mut self, ok: bool, message: impl FnOnce() -> String) {
        if !ok {
            self.messages.push(message());
        }
    }

    fn assert_none(self) {
        assert!(
            self.messages.is_empty(),
            "{} failed {} check(s):\n- {}",
            self.scenario,
            self.messages.len(),
            self.messages.join("\n- ")
        );
    }
}

mod cmd {
    pub static NO_ARGS: &[&str] = &[];

    pub static ACCOUNT: &str = "account";
    pub static AGENT: &str = "agent";
    pub static AGENT_TYPE: &str = "agent-type";
    pub static BUILD: &str = "build";
    pub static COMPLETION: &str = "completion";
    pub static COMPONENT: &str = "component";
    pub static CREATE: &str = "create";
    pub static DEPLOY: &str = "deploy";
    pub static GENERATE_BRIDGE: &str = "generate-bridge";
    pub static GET: &str = "get";
    pub static INVOKE: &str = "invoke";
    pub static LIST: &str = "list";
    pub static NEW: &str = "new";
    pub static PLUGIN: &str = "plugin";
    pub static PROFILE: &str = "profile";
    pub static REPL: &str = "repl";
    pub static RESOURCE: &str = "resource";
    pub static RETRY_POLICY: &str = "retry-policy";
    pub static SECRET: &str = "secret";
    pub static TEMPLATES: &str = "templates";
    pub static TOOL: &str = "tool";
    pub static UPSERT: &str = "upsert";
}

mod flag {
    pub static AGENT_TYPE_NAME: &str = "--agent-type-name";
    pub static COMPONENT_NAME: &str = "--component-name";
    pub static FORCE_BUILD: &str = "--force-build";
    pub static FORMAT: &str = "--format";
    pub static LANGUAGE: &str = "--language";
    pub static OUTPUT_DIR: &str = "--output-dir";
    pub static RESET: &str = "--reset";
    pub static SCRIPT: &str = "--script";
    pub static SHOW_SECRETS: &str = "--show-secrets";
    pub static STEP: &str = "--step";
    pub static TEMPLATE: &str = "--template";
    pub static YES: &str = "--yes";
}

mod pattern {
    pub static HELP_APPLICATION_COMPONENTS: &str = "Application components:";
    pub static HELP_APPLICATION_CUSTOM_COMMANDS: &str = "Application custom commands:";
    pub static HELP_USAGE: &str = "Usage:";
}

#[derive(Debug, Clone)]
enum CommandOutput {
    Stdout(String),
    Stderr(String),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartupPorts {
    router_port: u16,
    custom_request_port: u16,
    mcp_port: u16,
}

pub struct Output {
    quiet: bool,
    status: ExitStatus,
    output: Vec<CommandOutput>,
}

/// Exit code that a shell shows for a process that SIGPIPE has ended.
pub(crate) const CLOSED_OUTPUT_EXIT: i32 = 141;

/// When the reader of a closed output pipe goes away.
#[derive(Clone, Copy)]
enum CloseWhen {
    AtSpawn,
    #[allow(dead_code)]
    Quiet,
    AfterBytes(usize),
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum ClosedStream {
    Stdout,
    Stderr,
}

struct RawOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl RawOutput {
    fn success(&self) -> bool {
        self.status.success()
    }

    fn exit_code(&self) -> Option<i32> {
        self.status.code()
    }

    fn stdout(&self) -> &[u8] {
        &self.stdout
    }

    fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

impl Output {
    pub async fn stream_and_collect(
        quiet: bool,
        prefix: &str,
        child: &mut Child,
    ) -> std::io::Result<Self> {
        let stdout = child
            .stdout
            .take()
            .unwrap_or_else(|| panic!("Can't get {prefix} stdout"));

        let stderr = child
            .stderr
            .take()
            .unwrap_or_else(|| panic!("Can't get {prefix} stderr"));

        let (tx, mut rx) = mpsc::unbounded_channel();

        tokio::spawn({
            let prefix = format!("> {} - stdout:", prefix).green().bold();
            let tx = tx.clone();
            async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if !quiet {
                        println!("{prefix} {line}");
                    }
                    tx.send(CommandOutput::Stdout(line)).unwrap();
                }
            }
        });

        tokio::spawn({
            let prefix = format!("> {} - stderr:", prefix).red().bold();
            let tx = tx.clone();
            async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if !quiet {
                        println!("{prefix} {line}");
                    }
                    tx.send(CommandOutput::Stderr(line)).unwrap();
                }
            }
        });

        drop(tx);

        let mut output = vec![];
        while let Some(item) = rx.recv().await {
            output.push(item);
        }

        Ok(Self {
            quiet,
            status: child.wait().await?,
            output,
        })
    }

    fn stdout(&self) -> impl Iterator<Item = &str> {
        self.output.iter().filter_map(|output| match output {
            CommandOutput::Stdout(line) => Some(line.as_str()),
            CommandOutput::Stderr(_) => None,
        })
    }

    fn stdout_json<T: DeserializeOwned>(&self) -> Vec<T> {
        self.output
            .iter()
            .filter_map(|output| match output {
                CommandOutput::Stdout(line) => {
                    Some(serde_json::from_str::<T>(line).unwrap_or_else(|err| {
                        panic!("Failed to parse line as JSON: {err}, input line:\n{}", line)
                    }))
                }
                CommandOutput::Stderr(_) => None,
            })
            .collect()
    }

    fn stderr(&self) -> impl Iterator<Item = &str> {
        self.output.iter().filter_map(|output| match output {
            CommandOutput::Stdout(_) => None,
            CommandOutput::Stderr(line) => Some(line.as_str()),
        })
    }

    fn exit_code(&self) -> Option<i32> {
        self.status.code()
    }

    fn stdout_text(&self) -> String {
        self.stdout().join("\n")
    }

    fn stderr_text(&self) -> String {
        self.stderr().join("\n")
    }

    #[must_use]
    fn success(&self) -> bool {
        self.status.success()
    }

    #[must_use]
    fn success_or_dump(&self) -> bool {
        let success = self.status.success();
        if !success && self.quiet {
            self.dump();
        }
        success
    }

    fn dump(&self) {
        let std_out_prefix = "> golem-cli - stdout:".to_string().green().bold();
        let std_err_prefix = "> golem-cli - stderr:".to_string().red().bold();
        for output in &self.output {
            match output {
                CommandOutput::Stdout(line) => {
                    println!("{} {}", std_out_prefix, line);
                }
                CommandOutput::Stderr(line) => {
                    println!("{} {}", std_err_prefix, line);
                }
            }
        }
    }

    #[must_use]
    fn stdout_contains<S: AsRef<str>>(&self, text: S) -> bool {
        self.stdout()
            .map(strip_ansi_escapes::strip_str)
            .any(|line| line.contains(text.as_ref()))
    }

    fn stdout_contains_row_with_cells(&self, expected_cells: &[&str]) -> bool {
        self.stdout()
            .map(strip_ansi_escapes::strip_str)
            .any(|line| {
                let cells = line.split('|').map(str::trim).collect::<HashSet<_>>();
                expected_cells.iter().all(|cell| cells.contains(cell))
            })
    }

    #[must_use]
    fn stderr_contains<S: AsRef<str>>(&self, text: S) -> bool {
        self.stderr()
            .map(strip_ansi_escapes::strip_str)
            .any(|line| line.contains(text.as_ref()))
    }

    #[must_use]
    fn stdout_contains_ordered<S: AsRef<str>, I: IntoIterator<Item = S>>(
        &self,
        patterns: I,
    ) -> bool {
        contains_ordered(self.stdout(), patterns)
    }

    #[must_use]
    fn stderr_contains_ordered<S: AsRef<str>, I: IntoIterator<Item = S>>(
        &self,
        patterns: I,
    ) -> bool {
        contains_ordered(self.stderr(), patterns)
    }

    #[allow(dead_code)]
    #[must_use]
    fn stdout_count_lines_containing<S: AsRef<str>>(&self, text: S) -> usize {
        self.stdout()
            .filter(|line| line.contains(text.as_ref()))
            .count()
    }

    #[must_use]
    #[allow(dead_code)]
    fn stderr_count_lines_containing<S: AsRef<str>>(&self, text: S) -> usize {
        self.stderr()
            .filter(|line| line.contains(text.as_ref()))
            .count()
    }
}

#[derive(Debug)]
struct TestContext {
    quiet: bool,
    golem_path: PathBuf,
    golem_cli_path: PathBuf,
    _test_dir: Option<TempDir>,
    config_dir: TempDir,
    data_dir: TempDir,
    ports_file: PathBuf,
    working_dir: PathBuf,
    startup_ports: Option<StartupPorts>,
    server_process: Option<Child>,
    server_log: Option<PathBuf>,
    server_closed_stream: Option<ClosedStream>,
    server_args: Vec<String>,
    env: HashMap<String, String>,
}

impl Drop for TestContext {
    fn drop(&mut self) {
        if std::thread::panicking()
            && let Some(server_log) = &self.server_log
        {
            print_server_log_tail(server_log);
        }
        let server_process = self.server_process.take();
        tokio::spawn(async move {
            if let Some(mut server_process) = server_process {
                println!("{}", "> stopping golem server".bold());
                server_process.kill().await.unwrap();
            }
        });
    }
}

impl TestContext {
    fn new() -> Self {
        let quiet = std::env::var("QUIET")
            .ok()
            .and_then(|b| b.parse::<LenientBool>().ok())
            .unwrap_or_default()
            .0;

        let binary_profile = test_binary_profile();

        // NOTE: GOLEM_CLI_TEST_DIR is intended to be used for debugging one test at a time,
        //       locally, while keeping the test dir
        let (test_dir, working_dir) = match std::env::var("GOLEM_CLI_TEST_DIR") {
            Ok(path) if !path.trim().is_empty() => {
                let path = PathBuf::from(path);
                println!(
                    "{} {}",
                    "> using GOLEM_CLI_TEST_DIR override:".bold(),
                    path.display()
                );
                fs::create_dir_all(&path).unwrap();
                (None, path)
            }
            _ => {
                let test_dir = TempDir::new().unwrap();
                let working_dir = test_dir.path().to_path_buf();
                (Some(test_dir), working_dir)
            }
        };

        let mut env = HashMap::new();

        env.insert(
            "GOLEM_ENABLE_WASMTIME_FS_CACHE".to_string(),
            "true".to_string(),
        );

        env.insert("NO_COLOR".to_string(), "1".to_string());

        let sdk_overrides = sdk_overrides().unwrap().to_env_vars();
        println!("{} {:#?}", "> SDK Overrides:".bold(), sdk_overrides);
        env.extend(sdk_overrides);

        // NOTE: in quiet mode the server output is not shown on the console but captured in a log
        //       file, whose tail is printed when the test fails. GOLEM_CLI_TEST_SERVER_LOG_DIR
        //       selects a persistent directory for these logs (e.g. for CI artifacts); otherwise
        //       they live in the temporary test directory.
        let server_log = quiet.then(|| {
            let log_dir = match std::env::var("GOLEM_CLI_TEST_SERVER_LOG_DIR") {
                Ok(path) if !path.trim().is_empty() => {
                    let path = PathBuf::from(path);
                    fs::create_dir_all(&path).unwrap();
                    path
                }
                _ => working_dir.clone(),
            };
            log_dir.join(format!("golem-server-{}.log", Uuid::new_v4()))
        });

        let ctx = Self {
            quiet,
            golem_path: test_binary_path(&binary_profile, "golem"),
            golem_cli_path: test_binary_path(&binary_profile, "golem"),
            _test_dir: test_dir,
            config_dir: TempDir::new().unwrap(),
            data_dir: TempDir::new().unwrap(),
            ports_file: working_dir.join("golem-server-ports.json"),
            working_dir,
            startup_ports: None,
            server_args: Vec::new(),
            server_process: None,
            server_log,
            server_closed_stream: None,
            env,
        };

        info!(ctx = ?ctx ,"Created test context");

        ctx
    }

    #[allow(dead_code)]
    fn env(&self) -> &HashMap<String, String> {
        &self.env
    }

    fn env_mut(&mut self) -> &mut HashMap<String, String> {
        &mut self.env
    }

    fn add_env_var<K: Into<String>, V: Into<String>>(&mut self, key: K, value: V) {
        self.env_mut().insert(key.into(), value.into());
    }

    #[allow(dead_code)]
    fn custom_request_port(&self) -> u16 {
        self.startup_ports
            .as_ref()
            .map(|ports| ports.custom_request_port)
            .unwrap_or(9006)
    }

    #[allow(dead_code)]
    fn router_port(&self) -> u16 {
        self.startup_ports
            .as_ref()
            .expect("start_server must be called before router_port")
            .router_port
    }

    fn mcp_port(&self) -> u16 {
        self.startup_ports
            .as_ref()
            .expect("start_server must be called before mcp_port")
            .mcp_port
    }

    /// Base URL of the local worker service (the external invocation REST API),
    /// as discovered from the test server's random router port.
    #[allow(dead_code)]
    fn worker_service_url(&self) -> String {
        format!("http://localhost:{}", self.router_port())
    }

    fn rewrite_local_http_domain_ports(&self) {
        let Some(startup_ports) = self.startup_ports.as_ref() else {
            return;
        };

        if startup_ports.custom_request_port == 9006 {
            return;
        }

        for path in find_manifest_files(&self.working_dir) {
            if let Err(err) = replace_string_in_file(
                &path,
                "localhost:9006",
                &format!("localhost:{}", startup_ports.custom_request_port),
            ) {
                panic!(
                    "Failed to rewrite local http deployment domain in {}: {err}",
                    path.display()
                );
            }
        }
    }

    #[must_use]
    async fn cli<I, S>(&self, args: I) -> Output
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.cli_with_env(args, &[]).await
    }

    /// Runs the CLI with `env` added to the environment of the context.
    #[must_use]
    async fn cli_with_env<I, S>(&self, args: I, env: &[(&str, &str)]) -> Output
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.rewrite_local_http_domain_ports();

        let args = {
            let mut all_args = vec![
                "--config-dir".to_string(),
                self.config_dir.path().to_str().unwrap().to_string(),
            ];
            all_args.extend(
                args.into_iter()
                    .map(|a| a.as_ref().to_str().unwrap().to_string()),
            );
            all_args
        };
        let working_dir = fs::absolute_lexical_path(&self.working_dir).unwrap();

        println!(
            "{} {}",
            "> working directory:".bold(),
            working_dir.display()
        );
        println!("{} {}", "> golem-cli".bold(), args.iter().join(" ").blue());

        let mut child = Command::new(&self.golem_cli_path)
            .args(args)
            .env_remove("GOLEM_BUILTIN_LOCAL_URL")
            .envs(&self.env)
            .envs(env.iter().copied())
            .current_dir(&working_dir)
            .kill_on_drop(true)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        Output::stream_and_collect(self.quiet, "golem-cli", &mut child)
            .await
            .unwrap()
    }

    async fn cli_with_input<I, S>(&self, command_args: I, input: &[u8]) -> RawOutput
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.rewrite_local_http_domain_ports();

        let mut args = vec![
            "--config-dir".to_string(),
            self.config_dir.path().to_str().unwrap().to_string(),
        ];
        args.extend(
            command_args
                .into_iter()
                .map(|arg| arg.as_ref().to_str().unwrap().to_string()),
        );

        let working_dir = fs::absolute_lexical_path(&self.working_dir).unwrap();
        println!(
            "{} {}",
            "> working directory:".bold(),
            working_dir.display()
        );
        println!("{} {}", "> golem-cli".bold(), args.iter().join(" ").blue());

        let mut child = Command::new(&self.golem_cli_path)
            .args(args)
            .env_remove("GOLEM_BUILTIN_LOCAL_URL")
            .envs(&self.env)
            .current_dir(&working_dir)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let input = input.to_vec();

        let write_input = async move {
            stdin.write_all(&input).await?;
            stdin.shutdown().await
        };
        let read_stdout = async move {
            let mut bytes = Vec::new();
            stdout.read_to_end(&mut bytes).await?;
            Ok::<_, std::io::Error>(bytes)
        };
        let read_stderr = async move {
            let mut bytes = Vec::new();
            stderr.read_to_end(&mut bytes).await?;
            Ok::<_, std::io::Error>(bytes)
        };

        let (input_result, stdout, stderr) = tokio::join!(write_input, read_stdout, read_stderr);
        input_result.unwrap();

        RawOutput {
            status: child.wait().await.unwrap(),
            stdout: stdout.unwrap(),
            stderr: stderr.unwrap(),
        }
    }

    async fn cli_with_broken_stdout<I, S>(&self, command_args: I) -> RawOutput
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.cli_closing_output(command_args, ClosedStream::Stdout, CloseWhen::AtSpawn)
            .await
    }

    async fn cli_with_broken_stderr<I, S>(&self, command_args: I) -> RawOutput
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.cli_closing_output(command_args, ClosedStream::Stderr, CloseWhen::AtSpawn)
            .await
    }

    /// Closes the read end of stdout once the CLI has printed at least `bytes` bytes, as
    /// `head -c` does. The result holds the bytes that were read before the close.
    async fn cli_closing_stdout_after_bytes<I, S>(&self, command_args: I, bytes: usize) -> RawOutput
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.cli_closing_output(
            command_args,
            ClosedStream::Stdout,
            CloseWhen::AfterBytes(bytes),
        )
        .await
    }

    /// Runs the CLI, closes the read end of one of its output pipes when `when` says so, then
    /// collects the other pipe and the exit status.
    async fn cli_closing_output<I, S>(
        &self,
        command_args: I,
        closed: ClosedStream,
        when: CloseWhen,
    ) -> RawOutput
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.rewrite_local_http_domain_ports();

        let mut args = vec![
            "--config-dir".to_string(),
            self.config_dir.path().to_str().unwrap().to_string(),
        ];
        args.extend(
            command_args
                .into_iter()
                .map(|arg| arg.as_ref().to_str().unwrap().to_string()),
        );

        let working_dir = fs::absolute_lexical_path(&self.working_dir).unwrap();
        println!(
            "{} {}",
            "> working directory:".bold(),
            working_dir.display()
        );
        println!("{} {}", "> golem-cli".bold(), args.iter().join(" ").blue());

        let mut child = Command::new(&self.golem_cli_path)
            .args(args)
            .env_remove("GOLEM_BUILTIN_LOCAL_URL")
            .envs(&self.env)
            .current_dir(&working_dir)
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        let stdout: Pin<Box<dyn AsyncRead + Send>> = Box::pin(child.stdout.take().unwrap());
        let stderr: Pin<Box<dyn AsyncRead + Send>> = Box::pin(child.stderr.take().unwrap());
        let (mut closing, other) = match closed {
            ClosedStream::Stdout => (stdout, stderr),
            ClosedStream::Stderr => (stderr, stdout),
        };
        // The other pipe is drained meanwhile, so that it never blocks the CLI.
        let other = tokio::spawn(async move {
            let mut other = other;
            let mut bytes = Vec::new();
            other.read_to_end(&mut bytes).await.unwrap();
            bytes
        });

        let mut read_before_close = Vec::new();
        let mut buffer = [0u8; 4096];
        match when {
            CloseWhen::AtSpawn => {}
            CloseWhen::Quiet => loop {
                match tokio::time::timeout(Duration::from_secs(5), closing.read(&mut buffer)).await
                {
                    Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                    Ok(Ok(_)) => {}
                }
            },
            CloseWhen::AfterBytes(bytes) => {
                tokio::time::timeout(Duration::from_secs(120), async {
                    while read_before_close.len() < bytes {
                        let count = closing.read(&mut buffer).await.unwrap();
                        assert!(
                            count > 0,
                            "the CLI ended after {} of {bytes} bytes",
                            read_before_close.len()
                        );
                        read_before_close.extend_from_slice(&buffer[..count]);
                    }
                })
                .await
                .expect("the CLI did not print enough output before the reader left");
            }
        }
        drop(closing);

        let other = other.await.unwrap();
        let status = child.wait().await.unwrap();
        match closed {
            ClosedStream::Stdout => RawOutput {
                status,
                stdout: read_before_close,
                stderr: other,
            },
            ClosedStream::Stderr => RawOutput {
                status,
                stdout: other,
                stderr: read_before_close,
            },
        }
    }

    async fn cli_process_after<I, S>(
        &self,
        command_args: I,
        expected: &str,
        pause_after_match: Duration,
    ) -> Child
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let (child, mut stdout) = self.spawn_cli_process(command_args);

        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let line = stdout
                    .next_line()
                    .await
                    .expect("failed to read golem-cli stdout")
                    .expect("golem-cli exited before the expected output");
                println!("> golem-cli - stdout: {line}");
                if line.contains(expected) {
                    break;
                }
            }
        })
        .await
        .expect("failed to observe expected golem-cli output");
        tokio::time::sleep(pause_after_match).await;
        forward_stdout(stdout);

        child
    }

    /// Spawns golem-cli, forwards its stderr and returns its stdout lines.
    fn spawn_cli_process<I, S>(
        &self,
        command_args: I,
    ) -> (
        Child,
        tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    )
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.rewrite_local_http_domain_ports();

        let mut args = vec![
            "--config-dir".to_string(),
            self.config_dir.path().to_str().unwrap().to_string(),
        ];
        args.extend(
            command_args
                .into_iter()
                .map(|arg| arg.as_ref().to_str().unwrap().to_string()),
        );

        let working_dir = fs::absolute_lexical_path(&self.working_dir).unwrap();
        println!(
            "{} {}",
            "> working directory:".bold(),
            working_dir.display()
        );
        println!("{} {}", "> golem-cli".bold(), args.iter().join(" ").blue());

        let mut child = Command::new(&self.golem_cli_path)
            .args(args)
            .env_remove("GOLEM_BUILTIN_LOCAL_URL")
            .envs(&self.env)
            .current_dir(&working_dir)
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        let stdout = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
        tokio::spawn(async move {
            while let Ok(Some(line)) = stderr.next_line().await {
                eprintln!("> golem-cli - stderr: {line}");
            }
        });

        (child, stdout)
    }

    /// Spawns a long-running golem-cli command and returns the child together with the first
    /// stdout line that contains `expected`. Used for commands that report where they listen.
    async fn cli_process_after_line<I, S>(&self, command_args: I, expected: &str) -> (Child, String)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.rewrite_local_http_domain_ports();

        let mut args = vec![
            "--config-dir".to_string(),
            self.config_dir.path().to_str().unwrap().to_string(),
        ];
        args.extend(
            command_args
                .into_iter()
                .map(|arg| arg.as_ref().to_str().unwrap().to_string()),
        );

        let working_dir = fs::absolute_lexical_path(&self.working_dir).unwrap();
        println!(
            "{} {}",
            "> working directory:".bold(),
            working_dir.display()
        );
        println!("{} {}", "> golem-cli".bold(), args.iter().join(" ").blue());

        let mut child = Command::new(&self.golem_cli_path)
            .args(args)
            .env_remove("GOLEM_BUILTIN_LOCAL_URL")
            .envs(&self.env)
            .current_dir(&working_dir)
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
        tokio::spawn(async move {
            while let Ok(Some(line)) = stderr.next_line().await {
                eprintln!("> golem-cli - stderr: {line}");
            }
        });

        let matched = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let line = stdout
                    .next_line()
                    .await
                    .expect("failed to read golem-cli stdout")
                    .expect("golem-cli exited before the expected output");
                println!("> golem-cli - stdout: {line}");
                if line.contains(expected) {
                    break line;
                }
            }
        })
        .await
        .expect("failed to observe expected golem-cli output");
        tokio::spawn(async move {
            while let Ok(Some(line)) = stdout.next_line().await {
                println!("> golem-cli - stdout: {line}");
            }
        });

        (child, matched)
    }

    async fn cli_interactive<I, S, F>(&self, args: I, session_fn: F)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
        F: FnOnce(&mut dyn InteractiveSession) -> anyhow::Result<()> + Send + 'static,
    {
        self.rewrite_local_http_domain_ports();

        let args = {
            let mut all_args = vec![
                "--config-dir".to_string(),
                self.config_dir.path().to_str().unwrap().to_string(),
            ];
            all_args.extend(
                args.into_iter()
                    .map(|a| a.as_ref().to_str().unwrap().to_string()),
            );
            all_args
        };
        let working_dir = fs::absolute_lexical_path(&self.working_dir).unwrap();

        println!(
            "{} {}",
            "> working directory:".bold(),
            working_dir.display()
        );
        println!("{} {}", "> golem-cli".bold(), args.iter().join(" ").blue());

        let golem_cli_path = self.golem_cli_path.clone();
        let env = self.env.clone();
        let quiet = self.quiet;

        tokio::task::spawn_blocking(move || {
            let mut command = std::process::Command::new(golem_cli_path);
            command
                .current_dir(working_dir)
                .env_remove("GOLEM_BUILTIN_LOCAL_URL")
                .envs(env)
                .args(args);
            // The session runs in a PTY; ensure a capable terminal type so terminal
            // features like readline tab completion are not disabled (e.g. when the
            // parent environment has TERM=dumb or TERM unset).
            command.env("TERM", "xterm-256color");
            let mut session = expectrl::Session::spawn(command)
                .expect("failed to spawn interactive golem-cli session");

            if quiet {
                session_fn(&mut session as &mut dyn InteractiveSession)
            } else {
                let mut logged = expectrl::session::log(session, std::io::stdout())
                    .expect("failed to add logger");
                session_fn(&mut logged as &mut dyn InteractiveSession)
            }
        })
        .await
        .expect("failed to start interactive golem-cli session")
        .context("interactive session failed")
        .unwrap()
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use expectrl::process::unix::{Signal, WaitStatus};

    impl TestContext {
        /// Closes the read end of stdout once the CLI has printed nothing for a while, as `head`
        /// does after it has read enough.
        pub(super) async fn cli_closing_stdout_when_quiet<I, S>(&self, command_args: I) -> RawOutput
        where
            I: IntoIterator<Item = S>,
            S: AsRef<OsStr>,
        {
            self.cli_closing_output(command_args, ClosedStream::Stdout, CloseWhen::Quiet)
                .await
        }

        pub(super) async fn cli_ctrl_c_after<I, S>(
            &self,
            command_args: I,
            expected: &str,
            pause_after_match: Duration,
        ) -> i32
        where
            I: IntoIterator<Item = S>,
            S: AsRef<OsStr>,
        {
            self.rewrite_local_http_domain_ports();

            let mut args = vec![
                "--config-dir".to_string(),
                self.config_dir.path().to_str().unwrap().to_string(),
            ];
            args.extend(
                command_args
                    .into_iter()
                    .map(|arg| arg.as_ref().to_str().unwrap().to_string()),
            );

            let working_dir = fs::absolute_lexical_path(&self.working_dir).unwrap();
            let golem_cli_path = self.golem_cli_path.clone();
            let env = self.env.clone();
            let expected = expected.to_string();

            tokio::task::spawn_blocking(move || {
                let mut command = std::process::Command::new(golem_cli_path);
                command
                    .current_dir(working_dir)
                    .env_remove("GOLEM_BUILTIN_LOCAL_URL")
                    .envs(env)
                    .env("TERM", "xterm-256color")
                    .args(args);
                let mut session = expectrl::Session::spawn(command)
                    .expect("failed to spawn interactive golem-cli session");
                session.set_expect_timeout(Some(Duration::from_secs(30)));
                session
                    .expect(expected.as_str())
                    .expect("failed to observe invocation acceptance before Ctrl-C");
                std::thread::sleep(pause_after_match);
                session
                    .get_process_mut()
                    .signal(Signal::SIGINT)
                    .expect("failed to send Ctrl-C");
                session
                    .expect(Eof)
                    .expect("failed to observe EOF after Ctrl-C");

                match session
                    .get_process()
                    .wait()
                    .expect("failed to wait for golem-cli exit status")
                {
                    WaitStatus::Exited(_, code) => code,
                    status => panic!("golem-cli did not exit normally after Ctrl-C: {status:?}"),
                }
            })
            .await
            .expect("failed to run Ctrl-C CLI session")
        }
    }
}

impl TestContext {
    async fn cli_interactive_repl_test<I, S, F>(&mut self, args: I, session_fn: F)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
        F: FnOnce(&mut ReplTestSession) -> anyhow::Result<()> + Send + 'static,
    {
        let test_sync_events_file = ReplTestSession::init_test_sync_events(self);

        self.cli_interactive(args, move |repl| {
            let mut session = ReplTestSession::new(repl, test_sync_events_file);
            session_fn(&mut session)
        })
        .await;
    }

    async fn start_server(&mut self) {
        self.spawn_server();
        self.wait_for_server_startup().await;
    }

    fn spawn_server(&mut self) {
        assert!(self.server_process.is_none(), "server is already running");

        println!("{}", "> starting golem server".bold());
        println!(
            "{} {}",
            "> server config directory:".bold(),
            self.config_dir.path().display()
        );
        println!(
            "{} {}",
            "> server data directory:".bold(),
            self.data_dir.path().display()
        );

        if self.ports_file.exists() {
            std::fs::remove_file(&self.ports_file).unwrap_or_else(|err| {
                panic!(
                    "Failed to remove stale ports file {}: {err}",
                    self.ports_file.display()
                )
            });
        }

        let mut command = Command::new(&self.golem_path);
        command
            .args(self.server_run_args())
            .current_dir(&self.working_dir)
            .envs(&self.env);

        if let Some(server_log) = &self.server_log {
            println!("{} {}", "> server log file:".bold(), server_log.display());
            let log_file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(server_log)
                .unwrap_or_else(|err| {
                    panic!(
                        "Failed to open server log file {}: {err}",
                        server_log.display()
                    )
                });
            let log_file_stderr = log_file.try_clone().unwrap();
            command
                .stdout(Stdio::from(log_file))
                .stderr(Stdio::from(log_file_stderr));
        }

        match self.server_closed_stream {
            Some(ClosedStream::Stdout) => {
                command.stdout(Stdio::piped());
            }
            Some(ClosedStream::Stderr) => {
                command.stderr(Stdio::piped());
            }
            None => {}
        }

        let mut server_process = command.spawn().unwrap();
        match self.server_closed_stream {
            Some(ClosedStream::Stdout) => drop(server_process.stdout.take()),
            Some(ClosedStream::Stderr) => drop(server_process.stderr.take()),
            None => {}
        }
        self.server_process = Some(server_process);
    }

    async fn wait_for_server_startup(&mut self) {
        {
            let start = Instant::now();
            let timeout = Duration::from_secs(180);
            let sleep_interval = Duration::from_millis(100);
            loop {
                let server_process = self
                    .server_process
                    .as_mut()
                    .expect("server process should be running while waiting for startup");

                if let Some(exit_status) = server_process.try_wait().unwrap_or_else(|err| {
                    panic!("Failed to check golem server process status: {err}")
                }) {
                    panic!(
                        "Golem server exited before startup completed: {}",
                        exit_status
                    );
                }

                if self.startup_ports.is_none() && self.ports_file.exists() {
                    let ports = fs::read_to_string(&self.ports_file)
                        .and_then(|content| {
                            serde_json::from_str::<StartupPorts>(&content)
                                .map_err(anyhow::Error::from)
                        })
                        .unwrap_or_else(|err| {
                            panic!(
                                "Failed to parse ports file {}: {err}",
                                self.ports_file.display()
                            )
                        });

                    println!(
                        "{} router={}, custom-request={}, mcp={}",
                        "> discovered server ports:".bold(),
                        ports.router_port,
                        ports.custom_request_port,
                        ports.mcp_port
                    );
                    self.add_env_var(
                        "GOLEM_BUILTIN_LOCAL_URL",
                        format!("http://localhost:{}", ports.router_port),
                    );
                    self.startup_ports = Some(ports);
                }

                match self.startup_ports.as_ref() {
                    Some(ports) => {
                        let client = golem_client::api::HealthCheckClientLive {
                            context: golem_client::Context {
                                client: reqwest_middleware::ClientBuilder::new(
                                    reqwest::ClientBuilder::new()
                                        .danger_accept_invalid_certs(true)
                                        .build()
                                        .expect("Failed to build reqwest client"),
                                )
                                .build(),
                                base_url: Url::from_str(&format!(
                                    "http://localhost:{}",
                                    ports.router_port
                                ))
                                .expect("Failed to parse healthcheck URL"),
                                security_token: Security::Empty,
                            },
                        };

                        match client.healthcheck().await {
                            Ok(_) => {
                                println!("{} {}", "> server healthcheck".bold(), "ok".green());
                                break;
                            }
                            Err(err) => {
                                if start.elapsed() > timeout {
                                    println!(
                                        "{} {}, stopping",
                                        "> server healthcheck failed:".bold(),
                                        format!("{}", err).red()
                                    );
                                    panic!("Server is still not running, stopping");
                                }
                            }
                        }
                    }
                    None => {
                        if start.elapsed() > timeout {
                            panic!(
                                "Timed out waiting for golem server startup ports file: {}",
                                self.ports_file.display()
                            );
                        }
                    }
                }

                tokio::time::sleep(sleep_interval).await;
            }
        }
    }

    /// The arguments of `golem server run` that `start_server` passes, with the ones added by
    /// `add_server_args` at the end.
    fn server_run_args(&self) -> Vec<String> {
        let mut args: Vec<String> = [
            "server",
            "run",
            "--config-dir",
            self.config_dir.path().to_str().unwrap(),
            "--data-dir",
            self.data_dir.path().to_str().unwrap(),
            "--router-port",
            "0",
            "--custom-request-port",
            "0",
            "--mcp-port",
            "0",
            "--ports-file",
            self.ports_file.to_str().unwrap(),
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        args.extend(self.server_args.iter().cloned());
        args
    }

    #[allow(dead_code)]
    fn add_server_args<I: IntoIterator<Item = S>, S: Into<String>>(&mut self, args: I) {
        self.server_args.extend(args.into_iter().map(Into::into));
    }

    #[allow(dead_code)]
    async fn stop_server(&mut self) {
        if let Some(mut server_process) = self.server_process.take() {
            server_process.kill().await.unwrap();
        }
        self.startup_ports = None;
    }

    /// Runs `golem server run` with the arguments of `start_server` and expects it to exit
    /// before startup completes.
    #[allow(dead_code)]
    async fn run_server_expecting_startup_failure(&self) -> std::process::Output {
        assert!(self.server_process.is_none(), "server is already running");
        let output = tokio::time::timeout(
            Duration::from_secs(60),
            Command::new(&self.golem_path)
                .args(self.server_run_args())
                .current_dir(&self.working_dir)
                .envs(&self.env)
                .kill_on_drop(true)
                .output(),
        )
        .await
        .expect("golem server run did not exit")
        .unwrap();
        assert!(
            !output.status.success(),
            "golem server run unexpectedly succeeded"
        );
        output
    }

    fn enable_native_conformance_tool(&mut self) {
        self.add_env_var(
            golem_native_tool::conformance_fixture::TEST_FIXTURE_ENV,
            "1",
        );
    }

    fn cd<P: AsRef<Path>>(&mut self, path: P) {
        self.working_dir = self.working_dir.join(path.as_ref());
    }

    fn cwd_path(&self) -> &Path {
        &self.working_dir
    }

    fn cwd_path_join<P: AsRef<Path>>(&self, path: P) -> PathBuf {
        self.working_dir.join(path)
    }

    async fn component_wasm(&self, component_name: &str, preset: Option<&str>) -> PathBuf {
        let mut args = vec!["component", "manifest-trace", "-F", "json"];
        if let Some(preset) = preset {
            args.extend(["-P", preset]);
        }
        let output = self.cli(args).await;
        assert!(output.success_or_dump());
        let trace = output
            .stdout_json::<serde_json::Value>()
            .into_iter()
            .find(|trace| trace["componentName"] == component_name)
            .unwrap_or_else(|| panic!("missing manifest trace for {component_name}"));
        self.cwd_path_join(
            trace["properties"]["componentWasm"]["value"]
                .as_str()
                .unwrap(),
        )
    }

    fn test_data_path_join<P: AsRef<Path>>(&self, path: P) -> PathBuf {
        crate_path().join("test-data").join(path)
    }
}

/// Returns a minimal component file for app planner tests that seed extracted metadata separately.
///
/// These tests intentionally pair the placeholder bytes with goldenfile metadata for agent types
/// that are not present in the component. A future content-based cache key or metadata-vs-wasm
/// consistency check should update this helper and all callers together.
///
/// The file's modification time is backdated so that metadata files seeded afterwards are
/// strictly newer than prebuilt copies made with [`copy_placeholder_wasm`]. Build commands
/// that refresh the metadata must backdate the component wasm to 2000 before refreshing
/// the metadata, so that the metadata stays newer than the component wasm, as required
/// by the strict timestamp-based up-to-date checks.
/// Otherwise extraction would run against the placeholder, which exports no agent guest
/// interface.
fn placeholder_component_wasm(ctx: &TestContext) -> PathBuf {
    let path = ctx.cwd_path_join("placeholder-component.wasm");
    if !path.exists() {
        std::fs::write(&path, wat::parse_str("(component)").unwrap()).unwrap();
        backdate_mtime(&path);
    }
    path
}

/// Sets the file's modification time into the past, see [`placeholder_component_wasm`].
fn backdate_mtime(path: &Path) {
    let backdated = std::time::SystemTime::now() - Duration::from_secs(24 * 60 * 60);
    std::fs::File::options()
        .append(true)
        .open(path)
        .unwrap()
        .set_modified(backdated)
        .unwrap();
}

/// Copies the placeholder component wasm keeping its backdated modification time,
/// see [`placeholder_component_wasm`].
fn copy_placeholder_wasm(src: impl AsRef<Path>, dst: impl AsRef<Path>) {
    std::fs::copy(src.as_ref(), dst.as_ref()).unwrap();
    backdate_mtime(dst.as_ref());
}

fn extracted_component_metadata_relative_path(
    ctx: &TestContext,
    component_name: &str,
    source_wasm_path: &Path,
) -> PathBuf {
    let temp_dir = ctx.cwd_path_join("golem-temp");
    let component_name = ComponentName(component_name.to_string());
    extracted_component_metadata_path(
        &temp_dir,
        &component_name,
        source_wasm_path,
        golem_cli::version(),
    )
    .strip_prefix(ctx.cwd_path())
    .unwrap()
    .to_path_buf()
}

fn extracted_component_metadata_path_hash(
    ctx: &TestContext,
    component_name: &str,
    source_wasm_path: &Path,
) -> String {
    extracted_component_metadata_relative_path(ctx, component_name, source_wasm_path)
        .file_stem()
        .unwrap()
        .to_string_lossy()
        .strip_prefix(&format!("{component_name}-"))
        .unwrap()
        .to_string()
}

/// Seeds extracted metadata through the same path helper the app build uses.
///
/// Planner tests intentionally pair placeholder wasm bytes with goldenfile metadata for agent
/// types that are not present in the component. A future content-based cache key or
/// metadata-vs-wasm consistency check should update this helper and all callers together.
fn seed_full_extracted_metadata(
    ctx: &TestContext,
    component_name: &str,
    source_wasm_path: &Path,
    json: &str,
) -> PathBuf {
    let path = ctx.cwd_path_join(extracted_component_metadata_relative_path(
        ctx,
        component_name,
        source_wasm_path,
    ));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let metadata: ExtractedComponentMetadata = serde_json::from_str(json).unwrap();
    fs::write_str(&path, serde_json::to_string(&metadata).unwrap()).unwrap();
    path
}

fn extracted_metadata_json(json: &str) -> String {
    let agent_types: Vec<AgentTypeSchema> = serde_json::from_str(json).unwrap();
    serde_json::to_string(&ExtractedComponentMetadata {
        oplog_processor_config: None,
        agent_types,
        tools: Vec::new(),
        tool_middlewares: Vec::new(),
    })
    .unwrap()
}

fn seed_extracted_metadata(
    ctx: &TestContext,
    component_name: &str,
    source_wasm_path: &Path,
    json: &str,
) -> PathBuf {
    seed_full_extracted_metadata(
        ctx,
        component_name,
        source_wasm_path,
        &extracted_metadata_json(json),
    )
}

fn seed_empty_component(ctx: &TestContext, component_name: &str, wasm: impl AsRef<Path>) {
    let wasm = ctx.cwd_path_join(wasm);
    fs::create_dir_all(wasm.parent().unwrap()).unwrap();
    copy_placeholder_wasm(placeholder_component_wasm(ctx), &wasm);
    seed_extracted_metadata(ctx, component_name, &wasm, "[]");
    seed_extraction_marker(ctx, component_name);
}

fn seed_extraction_marker(ctx: &TestContext, component_name: &str) {
    let marker_dir = ctx.cwd_path_join("golem-temp/task-results");
    fs::create_dir_all(&marker_dir).unwrap();
    let component_name = ComponentName(component_name.to_string());
    TaskResultMarker::new(
        &marker_dir,
        ExtractComponentMetadataMarkerHash {
            component_name: &component_name,
        },
    )
    .unwrap()
    .run(|| Ok(()))
    .unwrap();
}

#[must_use]
fn contains_ordered<LS, L, PS, P>(lines: L, patterns: P) -> bool
where
    LS: AsRef<str>,
    L: IntoIterator<Item = LS>,
    PS: AsRef<str>,
    P: IntoIterator<Item = PS>,
{
    let mut patterns = patterns.into_iter();
    let mut pattern = patterns.next();
    let mut pattern_str = pattern.as_ref().map(|s| s.as_ref());
    let mut unmatched_lines = vec![];
    for line in lines {
        match pattern_str {
            Some(p) => {
                let line = line.as_ref();
                if line.contains(p) {
                    pattern = patterns.next();
                    pattern_str = pattern.as_ref().map(|s| s.as_ref());
                } else {
                    unmatched_lines.push(line.to_string());
                }
            }
            None => {
                break;
            }
        }
    }
    let remaining_patterns = pattern_str
        .into_iter()
        .map(|s| s.to_string())
        .chain(patterns.map(|s| s.as_ref().to_string()))
        .collect::<Vec<_>>();
    if !remaining_patterns.is_empty() {
        println!("---\n{}", "### Missing patterns:".red().underline());
        for pattern in &remaining_patterns {
            println!("{pattern}");
        }
        println!("{}", "### Unmatched lines:".yellow().underline());
        for line in unmatched_lines {
            println!("{line}");
        }
    }
    remaining_patterns.is_empty()
}

pub fn replace_strings_in_file(
    path: impl AsRef<Path>,
    replace: &[(&str, &str)],
) -> anyhow::Result<()> {
    let path = path.as_ref();
    let mut content = fs::read_to_string(path)?;
    for (from, to) in replace {
        content = content.replace(from, to);
    }
    fs::write_str(path, content)
}

pub fn replace_string_in_file(path: impl AsRef<Path>, from: &str, to: &str) -> anyhow::Result<()> {
    replace_strings_in_file(path, &[(from, to)])
}

fn find_manifest_files(root: &Path) -> Vec<PathBuf> {
    fn recurse(current: &Path, manifests: &mut Vec<PathBuf>) {
        if !current.is_dir() {
            return;
        }

        let entries = std::fs::read_dir(current)
            .unwrap_or_else(|err| panic!("Failed to read directory {}: {err}", current.display()));

        for entry in entries {
            let entry = entry.unwrap_or_else(|err| {
                panic!(
                    "Failed to read directory entry under {}: {err}",
                    current.display()
                )
            });
            let path = entry.path();

            if path.is_dir() {
                if matches!(
                    path.file_name().and_then(|name| name.to_str()),
                    Some(".git") | Some("node_modules") | Some("target") | Some("golem-temp")
                ) {
                    continue;
                }
                recurse(&path, manifests);
            } else if path.file_name().and_then(|name| name.to_str()) == Some("golem.yaml") {
                manifests.push(path);
            }
        }
    }

    let mut manifests = vec![];
    recurse(root, &mut manifests);
    manifests
}

#[allow(dead_code)]
pub trait InteractiveSession {
    fn set_expect_timeout(&mut self, timeout: Option<Duration>);
    fn send(&mut self, line: &str) -> anyhow::Result<()>;
    fn send_line(&mut self, line: &str) -> anyhow::Result<()>;
    fn expect_eof(&mut self) -> anyhow::Result<()>;
    fn expect_str(&mut self, expected: &str) -> anyhow::Result<()>;
    fn expect_regex(&mut self, expected: &str) -> anyhow::Result<()>;

    fn send_tab_complete_expect_str(&mut self, line: &str, expected: &str) -> anyhow::Result<()> {
        self.send_and_expect_str(&format!("{line}\t"), expected)
    }

    fn send_tab_list_expect_regex(&mut self, line: &str, expected: &str) -> anyhow::Result<()> {
        self.send_and_expect_regex(&format!("{line}\t\t"), expected)
    }

    fn send_and_expect_str(&mut self, line: &str, expected: &str) -> anyhow::Result<()> {
        self.send(line)?;
        self.expect_str(expected)
            .with_context(|| format!("after sending: {line:?}"))?;
        Ok(())
    }

    fn send_and_expect_regex(&mut self, line: &str, expected: &str) -> anyhow::Result<()> {
        self.send(line)?;
        self.expect_regex(expected)
            .with_context(|| format!("after sending: {line:?}"))?;
        Ok(())
    }

    fn send_line_and_expect_str(&mut self, line: &str, expected: &str) -> anyhow::Result<()> {
        self.send_line(line)?;
        self.expect_str(expected)
            .with_context(|| format!("after sending line: {line:?}"))?;
        Ok(())
    }

    fn send_line_and_expect_regex(&mut self, line: &str, expected: &str) -> anyhow::Result<()> {
        self.send_line(line)?;
        self.expect_regex(expected)
            .with_context(|| format!("after sending line: {line:?}"))?;
        Ok(())
    }
}

pub struct ReplTestSyncEventsFile {
    path: PathBuf,
    last_seq: u64,
}

impl ReplTestSyncEventsFile {
    pub fn new(path: PathBuf) -> Self {
        Self { path, last_seq: 0 }
    }

    pub fn wait_for_test_sync_event(
        &mut self,
        expected_event: &str,
        timeout: Duration,
    ) -> anyhow::Result<()> {
        let start = std::time::Instant::now();
        loop {
            let mut newest_seq = self.last_seq;
            let content = std::fs::read_to_string(&self.path).unwrap_or_default();

            for line in content.lines() {
                let value = match serde_json::from_str::<serde_json::Value>(line) {
                    Ok(value) => value,
                    Err(_) => continue,
                };

                let seq = match value.get("seq").and_then(|v| v.as_u64()) {
                    Some(seq) if seq > self.last_seq => seq,
                    _ => continue,
                };
                newest_seq = newest_seq.max(seq);

                if value
                    .get("event")
                    .and_then(|v| v.as_str())
                    .is_some_and(|event| is_matching_test_sync_event(expected_event, event))
                {
                    self.last_seq = seq;
                    return Ok(());
                }
            }

            self.last_seq = newest_seq;

            if start.elapsed() > timeout {
                return Err(anyhow::anyhow!(
                    "Timed out waiting for REPL test sync event {expected_event:?} in {}",
                    self.path.display()
                ));
            }

            sleep(Duration::from_millis(50));
        }
    }
}

fn is_matching_test_sync_event(expected_event: &str, actual_event: &str) -> bool {
    expected_event == actual_event
        || (expected_event == "repl_ready" && actual_event == "ready")
        || (expected_event == "completion_done" && actual_event == "complete_done")
}

pub struct ReplTestSession<'a> {
    repl: &'a mut dyn InteractiveSession,
    test_sync_events: ReplTestSyncEventsFile,
}

const REPL_TEST_SYNC_EVENT_TIMEOUT: Duration = Duration::from_secs(120);

impl<'a> ReplTestSession<'a> {
    fn init_test_sync_events(ctx: &mut TestContext) -> PathBuf {
        let test_sync_events_file = ctx.cwd_path_join(format!(
            ".golem-ts-repl-test-sync-events-{}.jsonl",
            Uuid::new_v4()
        ));
        std::fs::write(&test_sync_events_file, "").unwrap();

        let path = test_sync_events_file.to_string_lossy().to_string();
        ctx.add_env_var("GOLEM_TS_REPL_TEST_SYNC_EVENTS_FILE", path);

        test_sync_events_file
    }

    pub fn new(repl: &'a mut dyn InteractiveSession, test_sync_events_file: PathBuf) -> Self {
        Self {
            repl,
            test_sync_events: ReplTestSyncEventsFile::new(test_sync_events_file),
        }
    }

    pub fn set_expect_timeout(&mut self, timeout: Option<Duration>) {
        self.repl.set_expect_timeout(timeout);
    }

    pub fn expect_str(&mut self, expected: &str) -> anyhow::Result<()> {
        self.repl.expect_str(expected)
    }

    pub fn expect_regex(&mut self, expected: &str) -> anyhow::Result<()> {
        self.repl.expect_regex(expected)
    }

    pub fn send_line(&mut self, line: &str) -> anyhow::Result<()> {
        self.repl.send_line(line)
    }

    pub fn send_line_and_expect_regex(&mut self, line: &str, expected: &str) -> anyhow::Result<()> {
        self.repl.send_line_and_expect_regex(line, expected)
    }

    pub fn send_line_and_expect_str(&mut self, line: &str, expected: &str) -> anyhow::Result<()> {
        self.repl.send_line_and_expect_str(line, expected)
    }

    pub fn send_line_wait_eval_expect_str(
        &mut self,
        line: &str,
        expected: &str,
    ) -> anyhow::Result<()> {
        self.repl.send_line(line)?;
        self.repl.expect_str(expected)?;
        self.test_sync_events
            .wait_for_test_sync_event("eval_done", REPL_TEST_SYNC_EVENT_TIMEOUT)
    }

    pub fn send_line_wait_eval_expect_regex(
        &mut self,
        line: &str,
        expected: &str,
    ) -> anyhow::Result<()> {
        self.repl.send_line(line)?;
        self.repl.expect_regex(expected)?;
        self.test_sync_events
            .wait_for_test_sync_event("eval_done", REPL_TEST_SYNC_EVENT_TIMEOUT)
    }

    pub fn send_tab_wait_completion_expect_str(
        &mut self,
        line: &str,
        expected: &str,
    ) -> anyhow::Result<()> {
        self.repl.send(&format!("{line}\t"))?;
        self.repl.expect_str(expected)?;
        self.test_sync_events
            .wait_for_test_sync_event("completion_done", REPL_TEST_SYNC_EVENT_TIMEOUT)
    }

    pub fn send_tab_list_wait_completion_expect_regex(
        &mut self,
        line: &str,
        expected: &str,
    ) -> anyhow::Result<()> {
        self.repl.send(&format!("{line}\t\t"))?;
        self.repl.expect_regex(expected)?;
        self.test_sync_events
            .wait_for_test_sync_event("completion_done", REPL_TEST_SYNC_EVENT_TIMEOUT)
    }

    pub fn kill_line(&mut self) -> anyhow::Result<()> {
        self.repl.send("\u{15}")
    }

    pub fn send_ctrl_c(&mut self) -> anyhow::Result<()> {
        self.repl.send("\u{3}")
    }

    pub fn expect_eof(&mut self) -> anyhow::Result<()> {
        self.repl.expect_eof()
    }
}

impl<P, S> InteractiveSession for expectrl::Session<P, S>
where
    expectrl::Session<P, S>: Expect,
{
    fn set_expect_timeout(&mut self, timeout: Option<Duration>) {
        self.set_expect_timeout(timeout);
    }

    fn send(&mut self, line: &str) -> anyhow::Result<()> {
        Expect::send(self, line).with_context(|| format!("failed to send: {line}"))?;
        Ok(())
    }

    fn send_line(&mut self, line: &str) -> anyhow::Result<()> {
        Expect::send_line(self, line).with_context(|| format!("failed to send line: {line}"))?;
        Ok(())
    }

    fn expect_eof(&mut self) -> anyhow::Result<()> {
        self.expect(Eof).context("failed to match EOF")?;
        Ok(())
    }

    fn expect_str(&mut self, expected: &str) -> anyhow::Result<()> {
        self.expect(expected)
            .with_context(|| format!("failed to match string: {expected}"))?;
        Ok(())
    }

    fn expect_regex(&mut self, expected: &str) -> anyhow::Result<()> {
        self.expect(expectrl::Regex(expected))
            .with_context(|| format!("failed to match regex: {expected}"))?;
        Ok(())
    }
}

const SERVER_LOG_TAIL_LINES: usize = 300;

fn print_server_log_tail(server_log: &Path) {
    match std::fs::read_to_string(server_log) {
        Ok(content) => {
            let lines: Vec<&str> = content.lines().collect();
            let skipped = lines.len().saturating_sub(SERVER_LOG_TAIL_LINES);
            println!(
                "{} {} (last {} of {} lines)",
                "> golem server log:".bold(),
                server_log.display(),
                lines.len() - skipped,
                lines.len()
            );
            for line in &lines[skipped..] {
                println!("{line}");
            }
            println!("{}", "> end of golem server log".bold());
        }
        Err(err) => {
            println!(
                "{} {}: {err}",
                "> failed to read golem server log".bold(),
                server_log.display()
            );
        }
    }
}

pub(super) fn test_binary_profile() -> String {
    match std::env::var(GOLEM_CLI_TEST_BIN_PROFILE_ENV_VAR) {
        Ok(profile) if profile.trim().is_empty() => "debug".to_string(),
        Ok(profile)
            if profile == "debug"
                || profile == "dev-ci"
                || profile == "dev-release"
                || profile == "dev-release-ci" =>
        {
            profile
        }
        Ok(profile) => panic!(
            "Unsupported {GOLEM_CLI_TEST_BIN_PROFILE_ENV_VAR} value: {profile}. Expected 'debug', 'dev-ci', 'dev-release', or 'dev-release-ci'"
        ),
        Err(_) => "debug".to_string(),
    }
}

pub(super) fn test_binary_path(profile: &str, binary_name: &str) -> PathBuf {
    if let Ok(current_exe) = std::env::current_exe()
        && let Some(dir) = current_exe.parent()
    {
        let current_profile_dir = if dir.file_name() == Some(OsStr::new("deps")) {
            dir.parent()
        } else {
            Some(dir)
        };
        if let Some(target_dir) = current_profile_dir.and_then(Path::parent) {
            let profile_dir = target_dir.join(profile);
            let path = profile_dir.join(format!("{binary_name}{}", std::env::consts::EXE_SUFFIX));
            if path.exists() {
                return path;
            }
        }
    }

    if let Some(path) = std::env::var_os("CARGO_MAKE_CRATE_TARGET_DIRECTORY")
        .or_else(|| std::env::var_os("CARGO_TARGET_DIR"))
        .map(PathBuf::from)
        .map(|target_dir| {
            target_dir.join(format!(
                "{profile}/{binary_name}{}",
                std::env::consts::EXE_SUFFIX
            ))
        })
        .filter(|path| path.exists())
    {
        return path;
    }

    let path = workspace_path().join(format!(
        "target/{profile}/{binary_name}{}",
        std::env::consts::EXE_SUFFIX
    ));
    if !path.exists() {
        panic!(
            "{binary_name} binary for {profile} profile not found at {}. Build it first, or set {GOLEM_CLI_TEST_BIN_PROFILE_ENV_VAR}=debug to use the default debug binaries.",
            path.display()
        );
    }
    path
}

fn merge_into_manifest(path: &Path, update: &str) -> anyhow::Result<()> {
    let manifest = fs::read_to_string(path)?;
    let updated_manifest = edit::golem_yaml::merge_documents(&manifest, update)?;
    fs::write_str(path, updated_manifest)?;
    Ok(())
}

/// The Go component directory `golem new` created: the one holding go.mod.
fn go_component_dir(ctx: &TestContext) -> std::path::PathBuf {
    std::fs::read_dir(ctx.cwd_path())
        .unwrap()
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .find(|path| path.join("go.mod").exists())
        .unwrap_or_else(|| ctx.cwd_path().to_path_buf())
}

fn forward_stdout(mut stdout: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>) {
    tokio::spawn(async move {
        while let Ok(Some(line)) = stdout.next_line().await {
            println!("> golem-cli - stdout: {line}");
        }
    });
}
