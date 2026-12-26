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

//! A deterministic trap lists the frames that have no name as core `module:function` pairs, which
//! the name table of the named build resolves, and nothing else of the trap changes.

use crate::Tracing;
use golem_common::model::IdempotencyKey;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::AgentError;
use golem_common::{agent_key, data_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_test_framework::dsl::TestDsl;
use golem_test_framework::dsl::invocation_error::InvocationErrorExt;
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, TestWorkerExecutor,
    WorkerExecutorTestDependencies,
};
use tempfile::TempDir;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("agent_sdk_rust")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

const HINT: &str = "\nCore Wasm frames without names, as module:function: ";

/// The fixture with its core names removed, and the name table of its named twin.
struct StrippedFixture {
    _directory: TempDir,
    stripped: PrecompiledComponent,
    stripped_bytes: Vec<u8>,
    table: Vec<u8>,
    digest: String,
}

impl StrippedFixture {
    fn new(deps: &WorkerExecutorTestDependencies, named: &PrecompiledComponent) -> Self {
        let named_bytes = std::fs::read(
            deps.component_directory
                .join(format!("{}.wasm", named.wasm_name)),
        )
        .unwrap();
        let extracted = wasm_rquickjs::names::extract(&named_bytes).unwrap();
        let stripped_bytes = wasm_rquickjs::names::strip_core_names(&named_bytes).unwrap();
        let directory = TempDir::new().unwrap();
        let path = directory.path().join("stripped");
        std::fs::write(path.with_extension("wasm"), &stripped_bytes).unwrap();
        Self {
            _directory: directory,
            // The component directory joins an absolute name as that path.
            stripped: PrecompiledComponent {
                wasm_name: path.to_str().unwrap().to_string(),
                package_name: named.package_name.clone(),
            },
            stripped_bytes,
            table: extracted.table,
            digest: extracted.digest.to_hex().to_string(),
        }
    }

    /// Resolves the frames that `hinted` lists with the table, as `wasm-rquickjs decode-names`
    /// does for a user.
    fn decode(&self, hinted: &str) -> Vec<String> {
        let frames: Vec<String> = frame_list(hinted)
            .split_whitespace()
            .map(str::to_string)
            .collect();
        wasm_rquickjs::names::decode(&self.stripped_bytes, &self.table, &self.digest, &frames)
            .unwrap()
    }
}

/// The `module:function` list of the hint in `trap`.
fn frame_list(trap: &str) -> &str {
    trap.split_once(HINT)
        .and_then(|(_, rest)| rest.split_once('\n'))
        .map(|(frames, _)| frames)
        .unwrap_or_else(|| panic!("no frame list in:\n{trap}"))
}

/// The text of the deterministic trap that `error` reports.
fn trap_text(error: anyhow::Error) -> String {
    match error.worker_error() {
        Some(
            WorkerExecutorError::InvocationFailed {
                error: AgentError::DeterministicTrap(text),
                ..
            }
            | WorkerExecutorError::PreviousInvocationFailed {
                error: AgentError::DeterministicTrap(text),
                ..
            },
        ) => text.clone(),
        _ => panic!("expected a deterministic trap, got {error:#}"),
    }
}

async fn panic_trap(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    name: &str,
    key: &IdempotencyKey,
) -> String {
    let agent = agent_key!("RustMethodFailure", name);
    executor
        .start_agent(&component.id, agent.clone())
        .await
        .unwrap();
    trap_text(
        executor
            .invoke_and_await_agent_with_key(component, &agent, key, "panic", data_value!())
            .await
            .expect_err("the method panics"),
    )
}

#[test]
#[timeout("4m")]
async fn stripped_trap_lists_its_unnamed_frames_live_on_retry_and_for_later_work(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_rust")] named: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let fixture = StrippedFixture::new(deps, named);
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, &fixture.stripped).await?;
    let key = IdempotencyKey::fresh();

    let live = panic_trap(&executor, &component, "stripped", &key).await;

    // The hint follows the unchanged Wasmtime backtrace, whose frames have no names.
    let (trap, _) = live
        .split_once(HINT)
        .unwrap_or_else(|| panic!("no hint in:\n{live}"));
    assert!(trap.contains("<unknown>!<wasm function "), "{live}");
    // The decoder exists only from this CLI release; older ones reject the subcommand.
    assert!(
        live.contains(
            "`wasm-rquickjs` CLI 0.5.8 or later: `wasm-rquickjs decode-names --input <component.wasm>"
        ),
        "{live}"
    );
    // The listed frames are the stack of the panic: the table of the named twin resolves the
    // innermost one to the Rust abort of the panic.
    let decoded = fixture.decode(&live);
    assert!(
        decoded.first().is_some_and(|frame| frame.contains("abort")),
        "the innermost frame must resolve to the abort: {decoded:?}"
    );
    assert!(
        decoded.iter().any(|frame| frame.contains("panic")),
        "the frames must include the panic: {decoded:?}"
    );

    // A retry with the same key returns the recorded failure with its hint.
    let retried = trap_text(
        executor
            .invoke_and_await_agent_with_key(
                &component,
                &agent_key!("RustMethodFailure", "stripped"),
                &key,
                "panic",
                data_value!(),
            )
            .await
            .expect_err("the recorded failure is returned"),
    );
    assert_eq!(retried, live);

    // Later work on the failed agent reports the same failure.
    let previous = trap_text(
        executor
            .invoke_and_await_agent(
                &component,
                &agent_key!("RustMethodFailure", "stripped"),
                "value",
                data_value!(),
            )
            .await
            .expect_err("the failed agent rejects later work"),
    );
    assert_eq!(previous, live);
    Ok(())
}

#[test]
#[timeout("4m")]
async fn named_component_trap_gets_no_hint(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_rust")] named: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, named).await?;

    let named_trap = panic_trap(
        &test.executor,
        &test.component,
        "named",
        &IdempotencyKey::fresh(),
    )
    .await;

    assert!(!named_trap.contains(HINT), "{named_trap}");
    Ok(())
}
