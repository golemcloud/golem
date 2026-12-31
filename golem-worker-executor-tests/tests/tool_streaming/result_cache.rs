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

//! The reuse of the results of read-only tool commands that declare a TTL. Each run of a body of
//! the `cache-probe` tool or of the `cache-layer` middleware puts its own random number into the
//! result, so equal numbers prove that the body did not run again.

use super::support::{
    RustProviderFixture, canonical_command_input, expect_string_tool_result, set_filesystem_access,
};
use crate::Tracing;
use golem_api_grpc::proto::golem::registry::v1::{
    CursorExpiredEvent, RegistryInvalidationEvent, registry_invalidation_event,
};
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::agent::{OwnedAgentId, ParsedAgentKey};
use golem_common::model::application::ApplicationName;
use golem_common::model::caller::Caller;
use golem_common::model::card::owner::{PolymorphicToolOwnerPattern, ToolOwnerPattern};
use golem_common::model::card::recipient::RecipientPattern;
use golem_common::model::card::{
    CardId, CardManagedByRuntimeDerived, ClassPermissionPattern, PermissionPattern,
    PolymorphicCard, PolymorphicClassPermissionPattern, PolymorphicPermissionPattern, ScopeCard,
    StoredCard, ToolResourcePattern, ToolVerb,
};
use golem_common::model::environment::EnvironmentName;
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::OplogIndex;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::tool::{ToolFilesystemAccess, ToolName};
use golem_common::model::{AgentFingerprint, AgentStatus, IdempotencyKey, InvocationId};
use golem_common::schema::{SchemaValue, TypedSchemaValue};
use golem_common::{agent_key, data_value};
use golem_service_base::model::auth::AuthCtx;
use golem_test_framework::dsl::{CALL_TIMEOUT, TestDsl, within};
use golem_worker_executor::services::card::CardService;
use golem_worker_executor_test_utils::{
    EmulatedRegistryService, LastUniqueId, PrecompiledComponent, Teardown, TestCardService,
    TestExecutorOverrides, TestWorkerExecutor, WorkerExecutorTestDependencies, callers,
    initial_card, registry_test_card,
};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("tool_streaming_rust_caller")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_rust_provider")]
    PrecompiledComponent
);

const PROBE: &str = "cache-probe";
const OWNER_TYPE: &str = "ToolCacheCaller";
/// Longer than the TTL of `read-briefly`.
const BRIEF_TTL_PASSED: Duration = Duration::from_millis(1100);
const SHORT_SWEEP_INTERVAL: Duration = Duration::from_millis(200);

struct CacheFixture {
    runtime: RustProviderFixture,
    key: ParsedAgentKey,
    owner: OwnedAgentId,
    fingerprint: AgentFingerprint,
}

/// The random numbers in a result that passed two `cache-layer` occurrences.
#[derive(Debug, PartialEq, Eq)]
struct Runs {
    outer: String,
    inner: String,
    tool: String,
}

impl Runs {
    fn of(result: &str) -> Self {
        let parts = result.trim_end_matches(']').split('[').collect::<Vec<_>>();
        let [outer, inner, tool] = parts[..] else {
            panic!("expected the results of two layers and the tool, got {result}");
        };
        Self {
            outer: outer.to_string(),
            inner: inner.to_string(),
            tool: tool.to_string(),
        }
    }

    /// Whether the outer layer, the inner layer and the tool did not run again for `later`.
    fn reused_in(&self, later: &Self) -> [bool; 3] {
        [
            self.outer == later.outer,
            self.inner == later.inner,
            self.tool == later.tool,
        ]
    }
}

impl CacheFixture {
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        provider: &PrecompiledComponent,
        caller: &PrecompiledComponent,
        layers: &[bool],
    ) -> anyhow::Result<Self> {
        let runtime = RustProviderFixture::start(
            deps,
            last_unique_id,
            provider,
            caller,
            TestExecutorOverrides::default(),
        )
        .await?;
        Self::with_layers(deps, runtime, layers).await
    }

    /// Starts an owner without middleware whose cache is swept every [`SHORT_SWEEP_INTERVAL`].
    async fn with_short_sweeps(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        provider: &PrecompiledComponent,
        caller: &PrecompiledComponent,
    ) -> anyhow::Result<Self> {
        let runtime = RustProviderFixture::start(
            deps,
            last_unique_id,
            provider,
            caller,
            TestExecutorOverrides::configured(|config| {
                config.read_only_cache.cache_eviction_interval = SHORT_SWEEP_INTERVAL;
            }),
        )
        .await?;
        Self::with_layers(deps, runtime, &[]).await
    }

    /// Starts an owner whose `cache-probe` passes one `cache-layer` for each value of `layers`,
    /// which tells whether a cached result may skip that layer.
    async fn with_layers(
        deps: &WorkerExecutorTestDependencies,
        runtime: RustProviderFixture,
        layers: &[bool],
    ) -> anyhow::Result<Self> {
        let mut deployment = runtime.provider_deployment_bound_to(OWNER_TYPE);
        set_filesystem_access(&mut deployment, ToolFilesystemAccess::Allowed);
        if !layers.is_empty() {
            runtime
                .store_middleware(deps, "golem-it:tool-streaming-rust-middleware")
                .await?
                .install_for(
                    &mut deployment,
                    OWNER_TYPE,
                    PROBE,
                    &layers
                        .iter()
                        .map(|may_skip| match may_skip {
                            true => "cache-layer",
                            false => "cache-layer-that-always-runs",
                        })
                        .collect::<Vec<_>>(),
                );
            let chain = deployment
                .tool_declaration_middleware_chains
                .get_mut(&ToolName::try_from(PROBE).unwrap())
                .expect("the middleware is installed");
            for occurrence in &mut chain.occurrences {
                occurrence.filesystem_access = ToolFilesystemAccess::Allowed;
            }
        }
        runtime.deploy(deployment);
        let key = agent_key!("ToolCacheCaller", "owner");
        let owner = runtime
            .executor
            .start_agent(&runtime.caller.id, key.clone())
            .await?;
        let fingerprint = runtime
            .executor
            .get_worker_metadata(&owner)
            .await?
            .fingerprint;
        Ok(Self {
            runtime,
            key,
            owner,
            fingerprint,
        })
    }

    fn input(&self, command: &str, file: &str) -> anyhow::Result<TypedSchemaValue> {
        let probe = self
            .runtime
            .provider_metadata
            .tools
            .iter()
            .find(|tool| tool.name() == Some(PROBE))
            .ok_or_else(|| anyhow::anyhow!("the Rust provider exports {PROBE}"))?;
        canonical_command_input(
            probe,
            command,
            vec![("name", SchemaValue::String(file.to_string()))],
        )
    }

    fn caller(&self) -> Caller {
        callers::account(self.runtime.context.account_id)
    }

    /// Reads `file` with a tool call that a client makes on the owner.
    async fn hosted_read(&self, file: &str) -> anyhow::Result<String> {
        self.hosted_read_as(
            &self.runtime.executor,
            self.caller(),
            IdempotencyKey::fresh(),
            file,
        )
        .await
    }

    async fn hosted_read_as(
        &self,
        executor: &TestWorkerExecutor,
        caller: Caller,
        key: IdempotencyKey,
        file: &str,
    ) -> anyhow::Result<String> {
        self.hosted_call(executor, caller, key, None, "read", file)
            .await
    }

    /// Runs `command` for `file` as the same client as [`Self::hosted_read`].
    async fn hosted_command(&self, command: &str, file: &str) -> anyhow::Result<String> {
        self.hosted_call(
            &self.runtime.executor,
            self.caller(),
            IdempotencyKey::fresh(),
            None,
            command,
            file,
        )
        .await
    }

    async fn hosted_call(
        &self,
        executor: &TestWorkerExecutor,
        caller: Caller,
        key: IdempotencyKey,
        scope_card: Option<ScopeCard>,
        command: &str,
        file: &str,
    ) -> anyhow::Result<String> {
        let output = within(
            CALL_TIMEOUT,
            "the hosted call",
            executor.invoke_external_tool(
                &self.owner.agent_id,
                self.fingerprint,
                key,
                ToolName::try_from(PROBE).unwrap(),
                vec![command.to_string()],
                self.input(command, file)?,
                InvocationContextStack::fresh(),
                caller,
                scope_card,
            ),
        )
        .await??;
        expect_string_tool_result(output, "hosted call")
    }

    /// The results of the tool calls that the owner makes in one invocation.
    async fn run<const N: usize>(&self, steps: [&str; N]) -> anyhow::Result<Vec<String>> {
        within(
            CALL_TIMEOUT,
            "the steps of the owner",
            self.runtime.executor.invoke_and_await_typed(
                &self.runtime.caller,
                &self.key,
                "run",
                data_value!(steps.map(str::to_string).to_vec()),
            ),
        )
        .await?
    }
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_hosted_read_runs_again_after_a_mutating_method_finishes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = CacheFixture::start(deps, last_unique_id, provider, caller, &[]).await?;
    fixture.run(["write:note=one"]).await?;

    let first = fixture.hosted_read("note").await?;
    let second = fixture.hosted_read("note").await?;
    let other_input = fixture.hosted_read("other").await?;
    let still_reused = fixture.hosted_read("note").await?;
    fixture.run([]).await?;
    let after_method = fixture.hosted_read("note").await?;
    fixture.run(["write:note=two"]).await?;
    let after_write = fixture.hosted_read("note").await?;

    assert!(first.starts_with("one#"), "{first}");
    assert_eq!(second, first);
    assert!(other_input.starts_with("missing#"), "{other_input}");
    assert_eq!(
        still_reused, first,
        "a hosted call of a read-only command keeps the results"
    );
    assert!(after_method.starts_with("one#"), "{after_method}");
    assert_ne!(
        after_method, first,
        "the method can have changed something outside of its files"
    );
    assert!(after_write.starts_with("two#"), "{after_write}");
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_hosted_call_drops_tool_results_if_it_is_not_read_only_or_changes_a_file(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = CacheFixture::start(deps, last_unique_id, provider, caller, &[]).await?;

    let first = fixture.hosted_read("note").await?;
    // The command changes nothing, but it does not declare that.
    fixture.hosted_command("read-idempotently", "note").await?;
    let after_mutation = fixture.hosted_read("note").await?;
    // Read-only commands keep the results, also without a TTL.
    fixture.hosted_command("read-without-ttl", "note").await?;
    let after_read = fixture.hosted_read("note").await?;
    // This command declares that it is read-only, so only its file change drops the results.
    fixture.hosted_command("write-as-reader", "other").await?;
    let after_write = fixture.hosted_read("note").await?;

    assert_ne!(after_mutation, first);
    assert_eq!(after_read, after_mutation);
    assert_ne!(after_write, after_read);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_nested_result_is_not_reused_after_its_method_finishes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = CacheFixture::start(deps, last_unique_id, provider, caller, &[]).await?;

    let in_one_method = fixture.run(["read:note", "read:note"]).await?;
    let in_the_next = fixture.run(["read:note"]).await?;

    assert_eq!(in_one_method[1], in_one_method[0]);
    assert_ne!(in_the_next[0], in_one_method[0]);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_result_that_a_method_got_after_its_return_is_not_reused_by_the_next(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = CacheFixture::start(deps, last_unique_id, provider, caller, &[]).await?;

    fixture.run(["read-after-return:note"]).await?;
    // The owner is serial, so this method starts when the background work of the first ended.
    let next = fixture
        .run(["take-read-after-return:", "read:note"])
        .await?;

    assert!(next[0].starts_with("missing#"), "{next:?}");
    assert_ne!(next[1], next[0]);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_result_of_a_task_that_a_read_only_method_woke_is_not_reused_after_the_task_ends(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = CacheFixture::start(deps, last_unique_id, provider, caller, &[]).await?;

    fixture.run(["read-when-woken:note"]).await?;
    // The first method settled, because its task waits only for another method. The end of a
    // read-only method drops no results, so only the end of the task can.
    let woken: bool = within(
        CALL_TIMEOUT,
        "the method that wakes the task",
        fixture.runtime.executor.invoke_and_await_typed(
            &fixture.runtime.caller,
            &fixture.key,
            "wake",
            data_value!(),
        ),
    )
    .await??;
    // The owner is serial, so this method starts when the woken task has ended.
    let next = fixture
        .run(["take-read-after-return:", "read:note"])
        .await?;

    assert!(woken);
    assert!(next[0].starts_with("missing#"), "{next:?}");
    assert_ne!(next[1], next[0]);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn callers_and_authorities_do_not_share_a_tool_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = CacheFixture::start(deps, last_unique_id, provider, caller, &[]).await?;
    let executor = &fixture.runtime.executor;
    let as_system = executor.as_caller(AuthCtx::system());
    let read = |executor, caller| {
        fixture.hosted_read_as(executor, caller, IdempotencyKey::fresh(), "note")
    };

    let first = read(executor, fixture.caller()).await?;
    let other_caller = read(executor, callers::account(AccountId::new())).await?;
    let other_authority = read(&as_system, fixture.caller()).await?;
    let again = read(executor, fixture.caller()).await?;
    let nested = fixture.run(["read:note"]).await?;

    assert_ne!(other_caller, first);
    assert_ne!(other_authority, first);
    assert_ne!(nested, std::slice::from_ref(&first));
    assert_eq!(again, first);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn nested_calls_reuse_only_successful_results_of_commands_that_declare_a_ttl(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = CacheFixture::start(deps, last_unique_id, provider, caller, &[]).await?;

    let reads = fixture
        .run([
            "read:note",
            "read:note",
            "write:note=changed",
            "read:note",
            "read:note",
        ])
        .await?;
    let not_reusable = fixture
        .run([
            "read-without-ttl:note",
            "read-without-ttl:note",
            "read-idempotently:note",
            "read-idempotently:note",
            "fail:note",
            "fail:note",
            "write-as-reader:scratch",
            "write-as-reader:scratch",
        ])
        .await?;

    assert!(reads[0].starts_with("missing#"), "{reads:?}");
    assert_eq!(reads[1], reads[0]);
    assert!(
        reads[2].starts_with("changed#"),
        "a write between two calls of one invocation drops the result: {reads:?}"
    );
    assert_eq!(reads[3], reads[2]);
    for pair in not_reusable.chunks(2) {
        assert_ne!(pair[0], pair[1]);
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_write_to_the_private_directory_of_a_tool_keeps_tool_results(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = CacheFixture::start(deps, last_unique_id, provider, caller, &[]).await?;

    let results = fixture
        .run([
            "read:note",
            "write-as-reader:tmp/cache-probe/file",
            "write-as-reader:tmp/cache-probe/file",
            "read:note",
        ])
        .await?;

    assert!(
        results[1].len() == 16 && results[1].chars().all(|digit| digit.is_ascii_hexdigit()),
        "the write succeeds: {results:?}"
    );
    assert_eq!(
        results[2], results[1],
        "a call that writes only to its private directory has a reusable result"
    );
    assert_eq!(
        results[3], results[0],
        "the files of the agent did not change"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_call_from_a_tool_body_has_its_own_cached_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = CacheFixture::start(deps, last_unique_id, provider, caller, &[]).await?;

    let results = fixture
        .run(["relay:note", "relay:note", "relay:other", "relay:note"])
        .await?;

    assert_eq!(results[1], results[0]);
    assert_ne!(results[2], results[0]);
    assert_eq!(results[3], results[0]);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_result_is_not_reused_after_its_ttl(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = CacheFixture::start(deps, last_unique_id, provider, caller, &[]).await?;

    let brief = fixture.hosted_command("read-briefly", "note").await?;
    let long = fixture.hosted_read("note").await?;
    tokio::time::sleep(BRIEF_TTL_PASSED).await;
    let brief_later = fixture.hosted_command("read-briefly", "note").await?;
    let long_later = fixture.hosted_read("note").await?;

    assert_ne!(brief_later, brief);
    assert_eq!(long_later, long, "the longer TTL has not passed");
    Ok(())
}

/// The sweep must see the same files and wallet as a call does, or it would empty the cache.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_sweep_keeps_a_result_that_can_still_be_reused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = CacheFixture::with_short_sweeps(deps, last_unique_id, provider, caller).await?;
    fixture.run(["write:note=one"]).await?;
    let card = registry_test_card();
    fixture
        .runtime
        .executor
        .queue_card_install(&fixture.owner.agent_id, card)
        .await?;

    let first = fixture.hosted_read("note").await?;
    tokio::time::sleep(SHORT_SWEEP_INTERVAL * 5).await;
    let after_sweeps = fixture.hosted_read("note").await?;

    assert_eq!(after_sweeps, first);
    Ok(())
}

/// The owner does not hold the revoked card, so its wallet stays the same and only the sweep can
/// drop the result.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_sweep_drops_results_while_a_revocation_is_queued(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = CacheFixture::with_short_sweeps(deps, last_unique_id, provider, caller).await?;

    let first = fixture.hosted_read("note").await?;
    fixture
        .runtime
        .executor
        .queue_card_revocation(&fixture.owner.agent_id, CardId::new())
        .await?;
    tokio::time::sleep(SHORT_SWEEP_INTERVAL * 5).await;
    let after_sweeps = fixture.hosted_read("note").await?;

    assert_ne!(after_sweeps, first);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_changed_wallet_drops_tool_results(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = CacheFixture::start(deps, last_unique_id, provider, caller, &[]).await?;
    let executor = &fixture.runtime.executor;
    let agent_id = &fixture.owner.agent_id;
    let card = registry_test_card();

    let first = fixture.hosted_read("note").await?;
    executor.queue_card_install(agent_id, card.clone()).await?;
    let installed = fixture.hosted_read("note").await?;
    let installed_again = fixture.hosted_read("note").await?;
    executor
        .queue_card_revocation(agent_id, card.card_id())
        .await?;
    let revoked = fixture.hosted_read("note").await?;

    assert_ne!(installed, first);
    assert_eq!(installed_again, installed);
    assert_ne!(revoked, installed);
    Ok(())
}

/// The card arrives after the lookup that missed and before the body starts, so the body can
/// already run with it.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_result_of_a_body_during_which_the_wallet_changed_is_not_reused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = CacheFixture::start(deps, last_unique_id, provider, caller, &[]).await?;
    let executor = &fixture.runtime.executor;
    let agent_id = &fixture.owner.agent_id;

    let mut body = executor.gate_next_entity_body_start(agent_id);
    let change = async {
        within(CALL_TIMEOUT, "the start of the body", body.entered()).await?;
        executor
            .queue_card_install(agent_id, registry_test_card())
            .await?;
        body.release();
        anyhow::Ok(())
    };
    let (during_change, ()) = tokio::try_join!(fixture.hosted_read("note"), change)?;
    let after_change = fixture.hosted_read("note").await?;
    let again = fixture.hosted_read("note").await?;

    assert_ne!(after_change, during_change);
    assert_eq!(again, after_change);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_restart_drops_tool_results_and_replays_the_reused_ones(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut fixture = CacheFixture::start(deps, last_unique_id, provider, caller, &[]).await?;
    let reused_key = IdempotencyKey::fresh();
    let nested = fixture
        .run(["read:note", "read:note", "read-twice-at-once:note"])
        .await?;
    let first = fixture.hosted_read("note").await?;
    let reused = fixture
        .hosted_read_as(
            &fixture.runtime.executor,
            fixture.caller(),
            reused_key.clone(),
            "note",
        )
        .await?;

    fixture.runtime.executor = fixture.runtime.executor.restart(Teardown::Drop).await?;
    let nested_after_restart = fixture.run(["read:note", "read:note"]).await?;
    let retried = fixture
        .hosted_read_as(
            &fixture.runtime.executor,
            fixture.caller(),
            reused_key,
            "note",
        )
        .await?;
    let after_restart = fixture.hosted_read("note").await?;

    assert_eq!(nested, vec![nested[0].clone(); 4]);
    assert_eq!(reused, first);
    assert_ne!(nested_after_restart[0], nested[0]);
    assert_eq!(nested_after_restart[1], nested_after_restart[0]);
    assert_eq!(
        retried, first,
        "a retry gets the recorded result of the call that reused one"
    );
    assert_ne!(after_restart, first);
    Ok(())
}

/// A call to `command` for the file `name`.
fn probe_invocation(command: &str, name: &str) -> ToolResourcePattern {
    ToolResourcePattern::parse_with_definition(&format!("{command} {name:?}"), None)
        .expect("a valid tool invocation")
}

fn probe_grant(command: &str, name: &str) -> PolymorphicPermissionPattern {
    PolymorphicPermissionPattern::Tool(PolymorphicClassPermissionPattern {
        verb: Some(ToolVerb::Invoke),
        owner: PolymorphicToolOwnerPattern::EnvTool {
            tool: PROBE.to_string(),
        },
        recipient: RecipientPattern::Any,
        resource: probe_invocation(command, name),
    })
}

fn card(
    grants: Vec<PolymorphicPermissionPattern>,
    expires_at: Option<jiff::Timestamp>,
) -> StoredCard {
    StoredCard::Polymorphic(PolymorphicCard {
        card_id: CardId::new(),
        parent_ids: Vec::new(),
        lower_positive: grants,
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: jiff::Timestamp::now(),
        expires_at,
        system_card: false,
    })
}

/// Registers `card` and queues its installation into the owner's wallet.
async fn install_card(fixture: &CacheFixture, card: StoredCard) -> anyhow::Result<()> {
    let agent_id = fixture.owner.agent_id;
    TestCardService
        .create_runtime_card(
            card.clone(),
            CardManagedByRuntimeDerived {
                environment_id: fixture.runtime.context.default_environment_id,
                agent_id,
                invocation_key: InvocationId(uuid::Uuid::new_v4()),
                oplog_index: OplogIndex::INITIAL,
            },
        )
        .await?;
    fixture
        .runtime
        .executor
        .queue_card_install(&agent_id, card)
        .await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_lost_permission_refuses_a_call_that_had_a_cached_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    // The owner itself may only make the outer call of `layer-calls-twice`. The card permits the
    // plain read, and the other call that the layer makes to the tool.
    const INNER_REFUSED: &str = "layer-calls-twice";
    let mut runtime = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::default(),
    )
    .await?;
    runtime.caller = runtime
        .executor
        .component_dep(&runtime.context.default_environment_id, caller)
        .name("golem-it:tool-cache-restricted-caller")
        .update_agent_provision_config(OWNER_TYPE, |config| {
            let positive = &mut config.initial_permissions.lower_bound.positive;
            positive.retain(|grant| !matches!(grant, PolymorphicPermissionPattern::Tool(_)));
            positive.push(probe_grant("read", INNER_REFUSED));
        })
        .store()
        .await?;
    let fixture = CacheFixture::with_layers(deps, runtime, &[true]).await?;
    let executor = &fixture.runtime.executor;
    let agent_id = &fixture.owner.agent_id;
    let card = card(
        vec![
            probe_grant("read", "note"),
            probe_grant("read-briefly", INNER_REFUSED),
        ],
        None,
    );
    let read_inner_refused = format!("read:{INNER_REFUSED}");
    let steps = ["read:note", "read:note", read_inner_refused.as_str()];

    install_card(&fixture, card.clone()).await?;
    let permitted = fixture.run(steps).await?;
    executor
        .queue_card_revocation(agent_id, card.card_id())
        .await?;
    let refused = fixture.run(steps).await?;

    assert_eq!(permitted[1], permitted[0]);
    for result in &permitted {
        assert!(result.contains("missing#"), "{permitted:?}");
    }
    // The guest reports an RPC error as its debug text.
    for result in &refused {
        assert!(result.contains("Access denied"), "{refused:?}");
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn an_expired_card_drops_a_result_that_skips_middleware(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const CARD_LIFE: Duration = Duration::from_secs(5);
    let fixture = CacheFixture::start(deps, last_unique_id, provider, caller, &[true]).await?;
    let expires_at = jiff::Timestamp::now() + CARD_LIFE;
    install_card(
        &fixture,
        card(vec![probe_grant("read", "note")], Some(expires_at)),
    )
    .await?;

    let before = fixture.hosted_read("note").await?;
    assert!(
        jiff::Timestamp::now() < expires_at,
        "the card was valid during the first read"
    );
    tokio::time::sleep(CARD_LIFE).await;
    let after = fixture.hosted_read("note").await?;
    let again = fixture.hosted_read("note").await?;

    assert_ne!(after, before);
    assert_eq!(again, after);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_restart_replays_a_result_that_middleware_reused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    // The layer runs on every call, so the reuse is a call from inside its body.
    let mut fixture = CacheFixture::start(deps, last_unique_id, provider, caller, &[false]).await?;
    let before = fixture.run(["read:note", "read:note"]).await?;

    fixture.runtime.executor = fixture.runtime.executor.restart(Teardown::Drop).await?;
    let after = fixture.run(["read:note", "read:note"]).await?;

    let tool = |result: &String| {
        let (_, tool) = result.split_once('[').expect("a result of the layer");
        tool.to_string()
    };
    assert_eq!(tool(&before[1]), tool(&before[0]));
    assert_ne!(tool(&after[0]), tool(&before[0]));
    assert_eq!(tool(&after[1]), tool(&after[0]));
    Ok(())
}

/// The part of a hosted read that the tool inside one `cache-layer` returned.
async fn hosted_tool_run(
    fixture: &CacheFixture,
    executor: &TestWorkerExecutor,
) -> anyhow::Result<String> {
    let result = fixture
        .hosted_read_as(executor, fixture.caller(), IdempotencyKey::fresh(), "note")
        .await?;
    let (_, tool) = result.split_once('[').expect("a result of the layer");
    Ok(tool.to_string())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn authorities_do_not_share_results_behind_middleware(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    // The layer runs on every call, so only its call to the tool can reuse a result.
    let fixture = CacheFixture::start(deps, last_unique_id, provider, caller, &[false]).await?;
    let executor = &fixture.runtime.executor;
    let as_system = executor.as_caller(AuthCtx::system());
    let user = hosted_tool_run(&fixture, executor).await?;
    let system = hosted_tool_run(&fixture, &as_system).await?;
    let user_again = hosted_tool_run(&fixture, executor).await?;
    let system_again = hosted_tool_run(&fixture, &as_system).await?;

    assert_ne!(system, user);
    assert_eq!(user_again, user);
    assert_eq!(system_again, system);
    Ok(())
}

/// The authority of a request is not known to middleware that resumes after a restart.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn middleware_that_resumes_after_a_restart_reuses_no_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const BOTH_CALLS: &str = "layer-shows-two-calls";
    let mut fixture = CacheFixture::start(deps, last_unique_id, provider, caller, &[true]).await?;
    let key = IdempotencyKey::fresh();

    let mut layer = fixture
        .runtime
        .executor
        .gate_next_entity_body_start(&fixture.owner.agent_id);
    tokio::select! {
        entered = within(CALL_TIMEOUT, "the start of the layer", layer.entered()) => entered?,
        result = fixture.hosted_read_as(
            &fixture.runtime.executor,
            fixture.caller(),
            key.clone(),
            BOTH_CALLS,
        ) => anyhow::bail!("the read finished without its layer: {result:?}"),
    };
    // The restart then finds the call of the layer without its end.
    fixture
        .runtime
        .executor
        .commit_oplog(&fixture.owner.agent_id)
        .await?;
    fixture.runtime.executor = fixture.runtime.executor.restart(Teardown::Drop).await?;
    let resumed = fixture
        .hosted_read_as(&fixture.runtime.executor, fixture.caller(), key, BOTH_CALLS)
        .await?;
    let uninterrupted = fixture.hosted_read(BOTH_CALLS).await?;

    let calls_of_the_layer = |result: &str| {
        let (_, tool) = result.split_once('[').expect("a result of the layer");
        let (first, second) = tool
            .trim_end_matches(']')
            .split_once('|')
            .expect("two calls");
        (first.to_string(), second.to_string())
    };
    let (first, second) = calls_of_the_layer(&resumed);
    assert_ne!(second, first);
    let (first, second) = calls_of_the_layer(&uninterrupted);
    assert_eq!(second, first, "the layer did not resume");
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_cancel_during_the_reuse_of_a_result_keeps_the_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = CacheFixture::start(deps, last_unique_id, provider, caller, &[]).await?;
    let executor = &fixture.runtime.executor;
    let first = fixture.hosted_read("note").await?;

    // The call reserved its result before it records the `End`, so the cancel comes too late.
    let (entered, release) = executor.gate_next_oplog_function_end(
        &fixture.owner.agent_id,
        HostFunctionName::GolemEntityInvoke,
        false,
    );
    let cancel = async {
        within(CALL_TIMEOUT, "the end of the reused call", entered).await??;
        let running = executor
            .active_agent(&fixture.owner)
            .await
            .expect("the owner is active")
            .primary()
            .get_last_known_status()
            .await
            .running
            .executing()
            .next()
            .map(|running| *running.key())
            .expect("the hosted read is running");
        let requested = executor.cancel_invocation(&fixture.owner, &running).await?;
        release.send(()).expect("the end is held");
        anyhow::Ok(requested)
    };
    let (reused, requested) = tokio::try_join!(fixture.hosted_read("note"), cancel)?;
    let again = fixture.hosted_read("note").await?;

    assert!(requested);
    assert_eq!(reused, first);
    assert_eq!(again, first);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_crash_before_a_reused_result_is_recorded_runs_the_body(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = CacheFixture::start(deps, last_unique_id, provider, caller, &[]).await?;
    let first = fixture.hosted_read("note").await?;

    let (entered, release) = fixture.runtime.executor.gate_next_oplog_function_end(
        &fixture.owner.agent_id,
        HostFunctionName::GolemEntityInvoke,
        true,
    );
    let crash = async {
        within(CALL_TIMEOUT, "the end of the reused call", entered).await??;
        release.send(()).expect("the end is held");
        anyhow::Ok(())
    };
    let (recovered, ()) = tokio::try_join!(fixture.hosted_read("note"), crash)?;

    assert!(recovered.starts_with("missing#"), "{recovered}");
    assert_ne!(recovered, first);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_call_with_a_scope_card_always_runs(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = CacheFixture::start(deps, last_unique_id, provider, caller, &[]).await?;
    let scope_card = ScopeCard {
        scope_card_id: CardId::new(),
        root_card_ids: vec![initial_card(&fixture.runtime.caller, OWNER_TYPE)?.card_id()],
        lower_positive: vec![PermissionPattern::Tool(ClassPermissionPattern {
            verb: Some(ToolVerb::Invoke),
            owner: ToolOwnerPattern::Tool {
                account: AccountEmail::new("test@golem"),
                application: ApplicationName::try_from("test-app".to_string()).unwrap(),
                environment: EnvironmentName::try_from("test-env").unwrap(),
                tool: PROBE.to_string(),
            },
            recipient: RecipientPattern::Any,
            resource: probe_invocation("read", "note"),
        })],
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        expires_at: None,
    };
    let scoped_read = || {
        fixture.hosted_call(
            &fixture.runtime.executor,
            fixture.caller(),
            IdempotencyKey::fresh(),
            Some(scope_card.clone()),
            "read",
            "note",
        )
    };

    let without_card = fixture.hosted_read("note").await?;
    let first = scoped_read().await?;
    let second = scoped_read().await?;
    let without_card_again = fixture.hosted_read("note").await?;

    assert_ne!(first, without_card);
    assert_ne!(second, without_card);
    assert_ne!(second, first);
    assert_eq!(without_card_again, without_card);
    Ok(())
}

/// A client asks for a cached result while the executor does not get card events. The executor
/// must first learn that a card of the owner was revoked in the meantime.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_revocation_missed_by_the_executor_drops_the_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let registry = EmulatedRegistryService::start().await?;
    let runtime = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::default().with_registry_invalidations(&registry),
    )
    .await?;
    let card = card(vec![probe_grant("read", "note")], None);
    registry.add_card(initial_card(&runtime.caller, OWNER_TYPE)?);
    registry.add_card(card.clone());
    let fixture = CacheFixture::with_layers(deps, runtime, &[]).await?;
    let executor = &fixture.runtime.executor;
    within(CALL_TIMEOUT, "the card event subscription", async {
        while registry.invalidation_subscriber_count() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    executor
        .queue_card_install(&fixture.owner.agent_id, card.clone())
        .await?;
    let before = fixture.hosted_read("note").await?;
    let reused = fixture.hosted_read("note").await?;

    // Another client revokes the card, so this executor gets no event for it.
    let revoker = TestExecutorOverrides::default().with_registry(&registry);
    let revoker = revoker.create_card_service.as_ref().unwrap()();
    revoker.revoke_card(card.card_id()).await?;
    let card_reads = registry.hold_card_reads().await;
    let checks_before = registry.check_requests().len();
    registry.emit_invalidation(RegistryInvalidationEvent {
        event_id: 1,
        payload: Some(registry_invalidation_event::Payload::CursorExpired(
            CursorExpiredEvent {},
        )),
    })?;
    within(CALL_TIMEOUT, "the check of the cards", async {
        while registry.check_requests().len() == checks_before {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let recover = async {
        executor
            .wait_for_status(&fixture.owner, AgentStatus::Running, CALL_TIMEOUT)
            .await?;
        drop(card_reads);
        anyhow::Ok(())
    };
    let (after, ()) = tokio::try_join!(fixture.hosted_read("note"), recover)?;

    assert_eq!(reused, before);
    assert_ne!(after, before);
    Ok(())
}

async fn reused_through_two_layers(
    fixture: CacheFixture,
) -> anyhow::Result<([bool; 3], [bool; 3])> {
    let hosted = Runs::of(&fixture.hosted_read("note").await?);
    let hosted_again = Runs::of(&fixture.hosted_read("note").await?);
    let nested = fixture.run(["read:note", "read:note"]).await?;
    Ok((
        hosted.reused_in(&hosted_again),
        Runs::of(&nested[0]).reused_in(&Runs::of(&nested[1])),
    ))
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn a_cached_result_skips_only_the_innermost_layers_that_allow_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (layers, reused) in [
        ([true, true], [true, true, true]),
        ([false, true], [false, true, true]),
        ([true, false], [false, false, true]),
    ] {
        let fixture = CacheFixture::start(deps, last_unique_id, provider, caller, &layers).await?;
        assert_eq!(
            reused_through_two_layers(fixture).await?,
            (reused, reused),
            "layers {layers:?}"
        );
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_layer_result_is_stored_only_if_every_call_to_the_next_layer_has_a_cached_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = CacheFixture::start(deps, last_unique_id, provider, caller, &[true]).await?;
    let parts = |result: &str| {
        let (layer, tool) = result
            .split_once('[')
            .unwrap_or_else(|| panic!("a result of the layer: {result}"));
        (layer.to_string(), tool.to_string())
    };
    // Whether the layer and the tool did not run again.
    let reused = |results: &[String]| {
        let (first, second) = (parts(&results[0]), parts(&results[1]));
        (first.0 == second.0, first.1 == second.1)
    };

    let answered = fixture
        .run(["read:layer-answers", "read:layer-answers"])
        .await?;
    let recovered = fixture
        .run(["read:layer-recovers", "read:layer-recovers"])
        .await?;
    let wrote = fixture
        .run(["read:layer-writes", "read:layer-writes"])
        .await?;
    let called_twice = fixture.hosted_read("layer-calls-twice").await?;
    tokio::time::sleep(BRIEF_TTL_PASSED).await;
    let called_twice_later = fixture.hosted_read("layer-calls-twice").await?;

    assert!(!reused(&answered).0, "it did not call the tool");
    assert_eq!(reused(&recovered), (false, true), "one of its calls failed");
    assert_eq!(reused(&wrote), (false, false), "it changed a file");
    assert_eq!(
        reused(&[called_twice, called_twice_later]),
        (false, true),
        "its result expires with the first of the results that it used"
    );
    Ok(())
}
