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

use crate::app::build::command::execute_build_command;
use crate::app::build::plan::BuildStage;
use crate::app::context::BuildContext;
use crate::log::{LogColorize, LogIndent, log_action, log_warn_action};

pub async fn build_component(ctx: &BuildContext<'_>, stage: &BuildStage) -> anyhow::Result<()> {
    let component_name = &stage.component;
    let mut commands = stage.commands().peekable();

    if commands.peek().is_none() {
        log_warn_action(
            "Skipping",
            format!(
                "building {}, no build steps",
                component_name.as_str().log_color_highlight(),
            ),
        );
    } else {
        log_action(
            "Building",
            format!("{}", component_name.as_str().log_color_highlight()),
        );
        let _indent = LogIndent::new();

        ctx.application_context()
            .ensure_component_npm_common(component_name)?;
        for (command, requirements) in commands {
            execute_build_command(ctx, component_name, command, requirements).await?;
        }
    }

    let component = ctx.application().component(component_name);
    let wasm = component.wasm();
    anyhow::ensure!(
        wasm.is_file(),
        "Component WASM is not a file: {}",
        wasm.display()
    );

    if let Err(error) = super::presets::record(ctx.application(), &component).await {
        log_warn_action(
            "Recording",
            format!("build preset for {component_name}: {error:#}"),
        );
    }

    Ok(())
}
