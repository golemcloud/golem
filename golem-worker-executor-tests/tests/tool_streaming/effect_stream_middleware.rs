// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

use super::support::{
    ENTITY_INVOKE_FN, RustMiddleware, StoredToolProvider, environment_string_secret,
    extracted_metadata, wait_for_no_active_tool_work,
};
use super::*;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::public_oplog_entry::CancelledParams;
use golem_test_framework::oplog::OplogView;
use std::panic::catch_unwind;
use test_r::{test, timeout};

/// The agent type of the Effect caller fixture.
const EFFECT_AGENT_TYPE: &str = "EffectToolStreamingCaller";
/// The Effect provider's streaming tool, and the entity name of its leaf.
const EFFECT_TOOL: &str = "chunk-m-effect-streaming";
/// The universal pass-through middleware that wraps the Effect tool.
const UNIVERSAL_MIDDLEWARE: &str = "streaming-universal-pass-through";

/// An executor whose environment holds the Effect fixture secret, with the stored Effect provider
/// and caller. It deploys nothing.
struct EffectChain {
    context: TestContext,
    environment_state: Arc<TestEnvironmentStateService>,
    executor: TestWorkerExecutor,
    provider: StoredToolProvider,
    caller: ComponentDto,
}

impl EffectChain {
    /// Sets the environment secret `secret` before the executor starts, then stores the provider
    /// and the caller, in this order.
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        provider: &PrecompiledComponent,
        caller: &PrecompiledComponent,
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let environment_state = Arc::new(TestEnvironmentStateService::default());
        environment_state.set_agent_secret(environment_string_secret(
            context.default_environment_id,
            "secret",
            "matrix-secret-value",
        ));
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides::default().with_environment_state(&environment_state),
        )
        .await?;
        let provider_component = executor
            .component_dep(&context.default_environment_id, provider)
            .store()
            .await?;
        let caller = executor
            .component_dep(&context.default_environment_id, caller)
            .store()
            .await?;
        let provider_metadata = extracted_metadata(deps, &provider.wasm_name).await?;
        Ok(Self {
            context,
            environment_state,
            executor,
            provider: StoredToolProvider {
                component: provider_component,
                metadata: provider_metadata,
            },
            caller,
        })
    }

    /// The provider's tools, bound to [`EFFECT_AGENT_TYPE`].
    fn provider_deployment(&self) -> ToolDeploymentState {
        self.provider
            .deployment(self.context.account_id, EFFECT_AGENT_TYPE)
    }

    /// The provider deployment with [`UNIVERSAL_MIDDLEWARE`] of `middleware` around
    /// [`EFFECT_TOOL`].
    fn universal_deployment(&self, middleware: &RustMiddleware) -> ToolDeploymentState {
        let mut deployment = self.provider_deployment();
        middleware.install_for(
            &mut deployment,
            EFFECT_AGENT_TYPE,
            EFFECT_TOOL,
            &[UNIVERSAL_MIDDLEWARE],
        );
        deployment
    }

    /// Makes `deployment` the tool deployment of the caller component.
    fn deploy(&self, deployment: ToolDeploymentState) {
        self.environment_state.set_tool_deployment(
            self.context.default_environment_id,
            self.caller.id,
            self.caller.revision,
            Some(deployment),
        );
    }

    async fn store_middleware(
        &self,
        deps: &WorkerExecutorTestDependencies,
        stored_name: &str,
    ) -> anyhow::Result<RustMiddleware> {
        RustMiddleware::store(
            &self.executor,
            &self.context.default_environment_id,
            deps,
            stored_name,
        )
        .await
    }
}

#[derive(Debug, FromSchema)]
struct ChunkMEffectRuntimeObservation {
    success_stdout: Vec<u8>,
    success_bytes_read: u64,
    success_outcome: String,
    error_stdout: Vec<u8>,
    error_terminal: String,
}

fn assert_runtime_observation(observation: &ChunkMEffectRuntimeObservation) {
    assert_eq!(
        observation.success_stdout,
        [0, 127, 128, 255, 1, 2, 3, 250, 251]
    );
    assert_eq!(observation.success_bytes_read, 5);
    assert_eq!(observation.success_outcome, "success");
    assert_eq!(observation.error_stdout, [0, 127, 128, 255, 9, 8, 7]);
    assert_eq!(observation.error_terminal, "declared:expected");
}

/// The entity `Start`s of the Effect tool leaf.
fn effect_leaves(oplog: &[PublicOplogEntryWithIndex]) -> Vec<&PublicOplogEntryWithIndex> {
    oplog.entity_starts(PublicAgentEntityKind::Tool, EFFECT_TOOL)
}

/// Whether the immediate parent of the entity `Start` `entry` is the universal middleware.
fn is_under_universal_middleware(entry: &PublicOplogEntryWithIndex) -> bool {
    matches!(
        &entry.attribution,
        PublicOplogEntryAttribution::Entity(entity)
            if entity.ancestors.last().is_some_and(|ancestor|
                ancestor.entity.kind == PublicAgentEntityKind::ToolMiddleware
                    && ancestor.entity.name == UNIVERSAL_MIDDLEWARE)
    )
}

/// Panics unless every entity `Start` has exactly one `End` or `Cancelled` terminal.
fn assert_every_start_settled(oplog: &[PublicOplogEntryWithIndex]) {
    for start in oplog.starts_of(ENTITY_INVOKE_FN) {
        let start = start.oplog_index;
        assert_eq!(
            oplog.call(start).terminal_count(),
            1,
            "entity Start {start} must have exactly one End or Cancelled terminal"
        );
    }
}

/// Runs `chunk_m_runtime_observation`, checks the observation, and waits until the runtime
/// holds no tool work.
async fn observe_runtime(
    chain: &EffectChain,
    agent_id: &ParsedAgentKey,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<()> {
    let observation: ChunkMEffectRuntimeObservation = chain
        .executor
        .invoke_and_await_agent(
            &chain.caller,
            agent_id,
            "chunk_m_runtime_observation",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_runtime_observation(&observation);
    wait_for_no_active_tool_work(
        &chain.executor,
        worker_id,
        "the Effect Chunk M tool runtime to clean up",
    )
    .await
}

/// `assert_every_start_settled` rejects a second terminal of a completed leaf, whether `End` or
/// `Cancelled`, and a leaf without a terminal.
fn assert_settlement_check_rejects_bad_histories(
    oplog: &[PublicOplogEntryWithIndex],
    start: OplogIndex,
) {
    let terminal = oplog
        .iter()
        .find(
            |entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == start),
        )
        .expect("completed effect terminal");
    let PublicOplogEntry::End(end) = &terminal.entry else {
        unreachable!();
    };
    for extra_terminal in [
        terminal.entry.clone(),
        PublicOplogEntry::Cancelled(CancelledParams {
            timestamp: end.timestamp,
            start_index: start,
            partial: None,
            span_finished: None,
        }),
    ] {
        let mut invalid = oplog.to_vec();
        invalid.push(PublicOplogEntryWithIndex {
            oplog_index: oplog.last().unwrap().oplog_index.next(),
            attribution: terminal.attribution.clone(),
            entry: extra_terminal,
        });
        assert!(catch_unwind(|| assert_every_start_settled(&invalid)).is_err());
    }
    let mut unsettled = oplog.to_vec();
    unsettled.retain(
        |entry| !matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == start),
    );
    assert!(catch_unwind(|| assert_every_start_settled(&unsettled)).is_err());
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn effect_stream_runtime_middleware_replay_and_cleanup(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_effect_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_effect_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let chain = EffectChain::start(deps, last_unique_id, provider, caller).await?;
    chain.deploy(chain.provider_deployment());

    let agent_id = agent_key!(EFFECT_AGENT_TYPE, "chunk-m-effect-stream-runtime");
    let worker_id = chain
        .executor
        .start_agent(&chain.caller.id, agent_id.clone())
        .await?;

    // Without middleware, the success and declared-error leaves each run once.
    observe_runtime(&chain, &agent_id, &worker_id).await?;
    let bare_oplog = chain
        .executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        effect_leaves(&bare_oplog).len(),
        2,
        "success and declared-error leaves must each execute once"
    );
    assert_every_start_settled(&bare_oplog);

    // Through the universal middleware, after a crash, the replay does not repeat the bare
    // effects.
    let middleware = chain
        .store_middleware(deps, "golem-it:chunk-m-effect-stream-middleware")
        .await?;
    chain.deploy(chain.universal_deployment(&middleware));
    chain.executor.simulated_crash(&worker_id).await?;

    observe_runtime(&chain, &agent_id, &worker_id).await?;
    let final_oplog = chain
        .executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?;
    let leaves = effect_leaves(&final_oplog);
    assert_eq!(
        leaves.len(),
        4,
        "replay must not repeat the two bare effects; middleware success/error add two leaves"
    );
    assert!(
        leaves[2..]
            .iter()
            .all(|entry| is_under_universal_middleware(entry))
    );
    assert_every_start_settled(&final_oplog);
    assert_settlement_check_rejects_bad_histories(&final_oplog, leaves[0].oplog_index);

    // A completed replay adds only the newly requested effects.
    chain.executor.simulated_crash(&worker_id).await?;
    observe_runtime(&chain, &agent_id, &worker_id).await?;
    let replayed_oplog = chain
        .executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        effect_leaves(&replayed_oplog).len(),
        6,
        "completed replay must add only the two newly requested provider effects"
    );
    assert_every_start_settled(&replayed_oplog);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn effect_stream_explicit_cancellation_through_universal_middleware_settles_and_cleans_up(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_effect_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_effect_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let chain = EffectChain::start(deps, last_unique_id, provider, caller).await?;
    let middleware = chain
        .store_middleware(deps, "golem-it:chunk-m-effect-cancellation-middleware")
        .await?;
    chain.deploy(chain.universal_deployment(&middleware));

    let agent_id = agent_key!(EFFECT_AGENT_TYPE, "chunk-m-effect-cancellation");
    let worker_id = chain
        .executor
        .start_agent(&chain.caller.id, agent_id.clone())
        .await?;
    let cancellation: String = chain
        .executor
        .invoke_and_await_agent(
            &chain.caller,
            &agent_id,
            "chunk_m_cancellation_observation",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(cancellation, "invocation-cancelled");
    wait_for_no_active_tool_work(
        &chain.executor,
        &worker_id,
        "the Effect Chunk M tool runtime to clean up",
    )
    .await?;

    let oplog = chain
        .executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?;
    let leaves = effect_leaves(&oplog);
    assert_eq!(leaves.len(), 1, "cancellation must admit one leaf");
    assert!(is_under_universal_middleware(leaves[0]));
    assert_every_start_settled(&oplog);
    Ok(())
}
