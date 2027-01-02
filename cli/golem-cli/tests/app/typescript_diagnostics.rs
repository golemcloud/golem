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

//! S2: what `golem build` reports about the module-level code of a TypeScript app.
//!
//! The scenario builds each preset once and collects every assertion, so one failure does not
//! hide the others. Later TypeScript build diagnostics add their checks to
//! `typescript_app_with_module_level_config_read`.

use super::{Failures, TestContext, cmd, flag};
use golem_cli::fs;
use indoc::indoc;
use test_r::{test, timeout};

#[test]
#[timeout("15 minutes")]
async fn typescript_app_with_module_level_config_read() {
    let mut ctx = TestContext::new();
    ctx.start_server().await;
    let created = ctx
        .cli([flag::YES, cmd::NEW, "ts-diagnostics", flag::TEMPLATE, "ts"])
        .await;
    assert!(created.success_or_dump());
    ctx.cd("ts-diagnostics");
    let mut failures = Failures::new("S2");

    let deployed = ctx.cli(["-P", "quick", flag::YES, cmd::DEPLOY]).await;
    failures.check(deployed.success_or_dump(), || {
        "golem deploy with the quick preset failed".to_string()
    });

    fs::write_str(
        ctx.cwd_path_join("src/settings.ts"),
        indoc! {r#"
            import { getConfigValue } from 'golem:agent/host@2.0.0';
            import type { SchemaGraph } from 'golem:core/types@2.0.0';

            const metadata = { aliases: [], examples: [] };
            const typeNodes: SchemaGraph['typeNodes'] = [{ body: { tag: 'bool-type' }, metadata }];

            export const verbose: unknown = getConfigValue(['verbose'], { typeNodes, defs: [], root: 0 });
        "#},
    )
    .unwrap();
    let main = ctx.cwd_path_join("src/main.ts");
    let agents = fs::read_to_string(&main).unwrap();
    fs::write_str(
        &main,
        format!("import {{ verbose }} from './settings.js';\n{agents}\nconsole.log(verbose);\n"),
    )
    .unwrap();

    let failed = ctx.cli(["-P", "optimized", flag::YES, cmd::BUILD]).await;
    failures.check(!failed.success(), || {
        "golem build with the optimized preset accepted a module-level config read".to_string()
    });
    for (expected, message) in [
        (
            "Failed to pre-initialize component ts-diagnostics:ts-main at src/settings.ts:7:",
            "the error does not name the source file and line",
        ),
        (
            "`golem:agent/host@2.0.0#get-config-value`",
            "the error does not name the import",
        ),
    ] {
        failures.check(failed.stdout_contains(expected), || {
            format!("{message}: {expected:?} is missing")
        });
    }

    let bundle = ctx.cwd_path_join("golem-temp/ts-dist/ts-diagnostics-ts-main/main.js");
    let source = fs::read_to_string(&bundle).unwrap_or_default();
    failures.check(
        !source.is_empty() && !source.contains("sourceMappingURL"),
        || {
            format!(
                "{} is missing or refers to its source map",
                bundle.display()
            )
        },
    );

    failures.assert_none();
}
