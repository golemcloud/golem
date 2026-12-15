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

use crate::app::build::extract_component_metadata::extract_and_store_agent_types;
use crate::app::build::task_result_marker::GenerateBridgeReplMarkerHash;
use crate::app::build::up_to_date_check::new_task_up_to_date_check;
use crate::app::context::BuildContext;
use crate::bridge_gen::{BridgeMode, bridge_client_directory_name};
use crate::command_handler::Handlers;
use crate::command_handler::repl::load_repl_metadata;
use crate::command_handler::repl::supervisor::{ReplCommandSpec, reload_channel, run_repl_session};
use crate::context::Context;
use crate::log::{LogIndent, Output, log_action, log_skipping_up_to_date, logln, set_log_output};
use crate::model::app::BuildConfig;
use crate::model::language::GuestLanguage;
use crate::model::repl::{BridgeReplArgs, ReplMetadata, ReplScriptSource};
use crate::process::{CommandExt, ExitStatusExt, which};
use crate::sdk_overrides::sdk_overrides;
use crate::{binary_path_to_string, fs};
use golem_common::base_model::agent::AgentMode;
use golem_common::model::component::ComponentName;
use golem_common::schema::agent::InputSchema;
use heck::ToLowerCamelCase;
use indoc::formatdoc;
use itertools::Itertools;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use tokio::process::Command;

const TS_REPL_PACKAGE_NAME: &str = "@golemcloud/golem-ts-repl";

pub struct TypeScriptRepl {
    ctx: Arc<Context>,
}

impl TypeScriptRepl {
    pub fn new(ctx: Arc<Context>) -> Self {
        Self { ctx }
    }

    pub async fn run(&self, args: BridgeReplArgs) -> anyhow::Result<()> {
        if args.script.is_none() {
            return self.run_with_pty_supervisor(args).await;
        }

        {
            log_action("Preparing", "TypeScript REPL");
            let _indent = LogIndent::new();

            self.generate_repl_package(&args).await?;
        }

        logln("");

        loop {
            let result = self.prepare_command(&args).await?.spawn()?.wait().await?;

            if args.script.is_some() {
                set_log_output(Output::TracingDebug);
                return result.pipe_exit_status();
            }

            if result.code() != Some(75) {
                return result.check_exit_status();
            }

            {
                logln("");
                log_action("Reloading", "TypeScript REPL");
                let _indent = LogIndent::new();
                self.generate_repl_package(&args).await?;
                logln("");
            }
        }
    }

    async fn run_with_pty_supervisor(&self, args: BridgeReplArgs) -> anyhow::Result<()> {
        {
            log_action("Preparing", "TypeScript REPL");
            let _indent = LogIndent::new();

            self.generate_repl_package(&args).await?;
        }

        logln("");

        let command = self.prepare_command_spec(&args).await?;
        let (reload_coordinator, mut reload_driver) = reload_channel();
        let mut supervisor = tokio::task::spawn_blocking(move || {
            run_repl_session(command, Some(reload_coordinator))
        });

        loop {
            tokio::select! {
                result = &mut supervisor => {
                    let result = result??;
                    if result.exit.success {
                        return Ok(());
                    }
                    anyhow::bail!(
                        "Command failed with exit code: {}",
                        result.exit.code.unwrap_or(1)
                    );
                }
                request = reload_driver.request_rx.recv() => {
                    let Some(request) = request else {
                        continue;
                    };

                    logln("");
                    log_action("Reloading", "TypeScript REPL");
                    let _indent = LogIndent::new();
                    let result = async {
                        self.generate_repl_package(&args).await?;
                        logln("");
                        self.prepare_command_spec(&args).await
                    }
                    .await
                    .map_err(|err: anyhow::Error| format!("{err:#}"));
                    request.respond(result);
                }
            }
        }
    }

    async fn generate_repl_package(&self, args: &BridgeReplArgs) -> anyhow::Result<()> {
        self.ctx.reload_application().await?;
        let _application_lock = self.ctx.lock_application_for_writes().await?;
        let app_ctx = self.ctx.app_context_lock().await;
        let app_ctx = app_ctx.some_or_err()?;

        let repl_metadata = load_repl_metadata(app_ctx, GuestLanguage::TypeScript).await?;
        let package_json_path = args.repl_root_dir.join("package.json");
        let tsconfig_json_path = args.repl_root_dir.join("tsconfig.json");
        let repl_ts_path = args.repl_root_dir.join("repl.ts");
        let relative_bridge_sdk_unix_path = fs::path_to_unix_str(fs::strip_prefix_or_err(
            &args.repl_root_bridge_sdk_dir,
            &args.repl_root_dir,
        )?)?;

        new_task_up_to_date_check(app_ctx)
            .with_task_result_marker(GenerateBridgeReplMarkerHash {
                language: GuestLanguage::TypeScript,
                agent_type_names: repl_metadata.agents.keys().sorted().as_slice(),
            })?
            .with_sources(|| {
                repl_metadata
                    .agents
                    .values()
                    .map(|agent| agent.client_dir.as_path())
            })
            .with_targets(|| vec![&package_json_path, &tsconfig_json_path, &repl_ts_path])
            .run_async_or_skip(
                async || {
                    log_action("Generating", "TypeScript REPL package");
                    let _indent = LogIndent::new();

                    self.generate_package_json(
                        &repl_metadata,
                        &relative_bridge_sdk_unix_path,
                        &package_json_path,
                    )?;
                    self.generate_tsconfig_json(
                        &relative_bridge_sdk_unix_path,
                        &tsconfig_json_path,
                    )?;

                    let build_config = BuildConfig::new();
                    let execution = crate::app::build::BuildExecution::default();
                    let build_ctx = BuildContext::new(app_ctx, &build_config, &execution);
                    let method_parameter_names = self
                        .collect_agent_method_parameter_names(
                            &build_ctx,
                            &args.component_names,
                            &repl_metadata,
                        )
                        .await?;
                    self.generate_repl_ts(
                        args,
                        &repl_metadata,
                        &method_parameter_names,
                        &repl_ts_path,
                    )?;

                    Command::new(which("npm")?)
                        .arg("install")
                        .current_dir(&args.repl_root_dir)
                        .stream_and_wait_for_status("npm")
                        .await?
                        .check_exit_status()?;

                    Ok(())
                },
                || {
                    log_skipping_up_to_date("generating TypeScript REPL package");
                },
            )
            .await
    }

    fn generate_package_json(
        &self,
        repl_metadata: &ReplMetadata,
        relative_bridge_sdk_unix_path: &str,
        package_json_path: &Path,
    ) -> anyhow::Result<()> {
        let workspaces = repl_metadata
            .agents
            .keys()
            .map(|agent_type_name| {
                format!(
                    "{}/{}",
                    relative_bridge_sdk_unix_path,
                    bridge_client_directory_name(agent_type_name, BridgeMode::External)
                )
            })
            .collect::<Vec<_>>();

        let dependencies = repl_metadata
            .agents
            .keys()
            .map(|agent_type_name| {
                (
                    bridge_client_directory_name(agent_type_name, BridgeMode::External),
                    "*",
                )
            })
            .collect::<BTreeMap<_, _>>();

        let package_json = json!({
          "name": "repl",
          "type": "module",
          "private": true,
          "workspaces": workspaces,
          "dependencies": dependencies,
          "devDependencies": {
            TS_REPL_PACKAGE_NAME: sdk_overrides()?.ts_package_dep("golem-ts-repl")?,
            "tsx": "^4.7",
            "typescript": "^5.9"
          }
        });

        fs::write_str(
            package_json_path,
            serde_json::to_string_pretty(&package_json)?,
        )
    }

    fn generate_tsconfig_json(
        &self,
        relative_bridge_sdk_unix_path: &str,
        tsconfig_json_path: &Path,
    ) -> anyhow::Result<()> {
        let tsconfig_json = json!({
          "compilerOptions": {
            "composite": true,
            "declaration": true,
            "esModuleInterop": true,
            "forceConsistentCasingInFileNames": true,
            "module": "NodeNext",
            "moduleResolution": "nodenext",
            "skipLibCheck": true,
            "sourceMap": true,
            "strict": true,
            "target": "ES2022",
            "types": ["node"],
            "lib": ["ES2022"]
          },
          "include": [
            "repl.ts",
            format!("{}/**/*.ts", relative_bridge_sdk_unix_path)
          ]
        });

        fs::write_str(
            tsconfig_json_path,
            serde_json::to_string_pretty(&tsconfig_json)?,
        )
    }

    fn generate_repl_ts(
        &self,
        args: &BridgeReplArgs,
        repl_metadata: &ReplMetadata,
        method_parameter_names: &BTreeMap<String, BTreeMap<String, Vec<String>>>,
        repl_ts_path: &Path,
    ) -> anyhow::Result<()> {
        let agents_config = repl_metadata
            .agents
            .iter()
            .map(|(agent_type_name, agent_metadata)| {
                let client_package_name =
                    bridge_client_directory_name(agent_type_name, BridgeMode::External);
                let client_package_imported_name = client_package_name.to_lower_camel_case();
                let mode = match agent_metadata.mode {
                    AgentMode::Durable => "durable",
                    AgentMode::Ephemeral => "ephemeral",
                };
                let parameter_names_json = method_parameter_names
                    .get(agent_type_name.as_str())
                    .map(serde_json::to_string)
                    .unwrap_or_else(|| Ok("{}".to_string()))?;
                Ok::<String, anyhow::Error>(formatdoc! {"
                    '{agent_type_name}': {{
                      clientPackageName: {client_package_name},
                      clientPackageImportedName: {client_package_imported_name},
                      mode: {mode},
                      methodParameterNames: {parameter_names_json},
                      package: await import({client_package_name}),
                    }}",
                    client_package_name = js_string_literal(client_package_name)?,
                    client_package_imported_name = js_string_literal(client_package_imported_name)?,
                    mode = js_string_literal(mode)?
                })
            })
            .collect::<Result<Vec<_>, _>>()?
            .join(",\n")
            .lines()
            .enumerate()
            .map(|(idx, l)| {
                if idx == 0 {
                    l.to_string()
                } else {
                    format!("    {}", l)
                }
            })
            .join("\n");

        let repl_ts = formatdoc! {"
                import 'tsx/patch-repl';
                const {{ Repl }} = await import({ts_repl_package_name});

                const repl = new Repl({{
                  binary: {binary},
                  appMainDir: {app_main_dir},
                  agents: {{
                  {agents_config}
                  }},
                  historyFile: {repl_history_file_path},
                  cliCommandsMetadataJsonPath: {repl_cli_commands_metadata_json_path},
                }});

                void repl.run();
            ",
            binary = js_string_literal(binary_path_to_string()?)?,
            app_main_dir = js_string_literal(args.app_main_dir.display().to_string())?,
            repl_history_file_path = js_string_literal(args.repl_history_file_path.display().to_string())?,
            repl_cli_commands_metadata_json_path =
                js_string_literal(args.repl_cli_commands_metadata_json_path.display().to_string())?,
            ts_repl_package_name = js_string_literal(TS_REPL_PACKAGE_NAME)?,
        };

        fs::write_str(repl_ts_path, repl_ts)
    }

    async fn collect_agent_method_parameter_names(
        &self,
        build_ctx: &BuildContext<'_>,
        component_names: &[ComponentName],
        repl_metadata: &ReplMetadata,
    ) -> anyhow::Result<BTreeMap<String, BTreeMap<String, Vec<String>>>> {
        let mut method_parameter_names = BTreeMap::new();
        let agent_type_names = repl_metadata
            .agents
            .keys()
            .map(|name| name.as_str())
            .collect::<std::collections::BTreeSet<_>>();

        for component_name in component_names {
            let agent_types = extract_and_store_agent_types(build_ctx, component_name).await?;

            for agent_type in agent_types {
                if !agent_type_names.contains(agent_type.type_name.as_str()) {
                    continue;
                }

                let entry = method_parameter_names
                    .entry(agent_type.type_name.as_str().to_string())
                    .or_insert_with(BTreeMap::new);

                for method in agent_type.methods {
                    let InputSchema::Parameters(fields) = method.input_schema;
                    let args = fields.into_iter().map(|field| field.name).collect();
                    entry.entry(method.name).or_insert(args);
                }
            }
        }

        Ok(method_parameter_names)
    }

    async fn prepare_command(&self, args: &BridgeReplArgs) -> anyhow::Result<Command> {
        let mut command = Command::new(which("npx")?);

        command
            .current_dir(&args.repl_root_dir)
            .args(["tsx", "repl.ts"])
            .envs(self.ctx.repl_handler().repl_server_env_vars().await?)
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit())
            .stdin(std::process::Stdio::inherit());

        if args.disable_auto_imports {
            command.arg("--disable-auto-imports");
        }
        if !args.stream_logs {
            command.arg("--disable-stream");
        }
        if let Some(script) = &args.script {
            match script {
                ReplScriptSource::Inline(script) => {
                    command.arg("--script");
                    command.arg(script);
                }
                ReplScriptSource::FromFile(path) => {
                    command.arg("--script-file");
                    command.arg(fs::path_to_str(path)?);
                }
            }
        }

        Ok(command)
    }

    async fn prepare_command_spec(&self, args: &BridgeReplArgs) -> anyhow::Result<ReplCommandSpec> {
        let mut command_args = vec!["tsx".to_string(), "repl.ts".to_string()];

        if args.disable_auto_imports {
            command_args.push("--disable-auto-imports".to_string());
        }
        if !args.stream_logs {
            command_args.push("--disable-stream".to_string());
        }
        if let Some(script) = &args.script {
            match script {
                ReplScriptSource::Inline(script) => {
                    command_args.push("--script".to_string());
                    command_args.push(script.clone());
                }
                ReplScriptSource::FromFile(path) => {
                    command_args.push("--script-file".to_string());
                    command_args.push(fs::path_to_str(path)?.to_string());
                }
            }
        }

        Ok(ReplCommandSpec {
            program: which("npx")?,
            args: command_args,
            cwd: args.repl_root_dir.clone(),
            env: self.ctx.repl_handler().repl_server_env_vars().await?,
        })
    }
}

fn js_string_literal(s: impl AsRef<str>) -> anyhow::Result<String> {
    Ok(serde_json::to_string(s.as_ref())?)
}
