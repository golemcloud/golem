// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

use super::support::{RustProviderFixture, canonical_command_input, reach_awaiting_promise};
use crate::Tracing;
use golem_common::model::agent::{OwnedAgentId, ParsedAgentKey};
use golem_common::model::entity::EnvOverlay;
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::{OplogIndex, PublicAgentEntityKind, PublicOplogEntryAttribution};
use golem_common::model::tool::ToolName;
use golem_common::model::{AgentFingerprint, AgentInvocationResult, IdempotencyKey};
use golem_common::schema::{FromSchema, TypedSchemaValue};
use golem_common::{agent_key, data_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_test_framework::dsl::{CALL_TIMEOUT, TestDsl, within};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, PromiseCheckpointServer, Teardown, TestExecutorOverrides,
    WorkerExecutorTestDependencies, callers,
};
use std::collections::{BTreeMap, BTreeSet};
use test_r::{inherit_test_dep, test, timeout};
use tokio::task::JoinHandle;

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

const PROBE: &str = "env-overlay-probe";
const LAYER: &str = "env-overlay-layer";
const OBSERVE: &str = "observe";
const SERIAL: &str = "EnvOverlayCaller";
const CONCURRENT: &str = "OverlappingEnvOverlayCaller";
const OWNER_TERM: &str = "owner-term";
const RECOVERY_COLUMNS: &str = "99";
type RecordedChain = Vec<Option<BTreeMap<String, String>>>;

#[derive(Debug, PartialEq, Eq, FromSchema)]
struct Observation {
    term: Option<String>,
    columns: Option<String>,
    lines: Option<String>,
    golem_agent_id: Option<String>,
}

type ProbeCall = JoinHandle<Result<AgentInvocationResult, WorkerExecutorError>>;

struct OverlayFixture {
    runtime: RustProviderFixture,
    checkpoints: PromiseCheckpointServer,
    input: TypedSchemaValue,
}

struct Owner {
    key: ParsedAgentKey,
    id: OwnedAgentId,
    fingerprint: AgentFingerprint,
}

impl Owner {
    fn expected(&self, term: &str, columns: Option<&str>, lines: Option<&str>) -> Observation {
        Observation {
            term: Some(term.into()),
            columns: columns.map(str::to_owned),
            lines: lines.map(str::to_owned),
            golem_agent_id: Some(self.id.agent_id.to_string()),
        }
    }
}

impl OverlayFixture {
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        provider: &PrecompiledComponent,
        caller: &PrecompiledComponent,
        agent_type: &str,
    ) -> anyhow::Result<Self> {
        let runtime = RustProviderFixture::start(
            deps,
            last_unique_id,
            provider,
            caller,
            TestExecutorOverrides::default(),
        )
        .await?;
        let middleware = runtime
            .store_middleware(deps, "golem-it:tool-streaming-rust-middleware")
            .await?;
        let mut deployment = runtime.provider_deployment_bound_to(agent_type);
        middleware.install_for(&mut deployment, agent_type, PROBE, &[LAYER, LAYER]);
        runtime.deploy(deployment);
        let probe = runtime
            .provider_metadata
            .tools
            .iter()
            .find(|tool| tool.name() == Some(PROBE))
            .ok_or_else(|| anyhow::anyhow!("the Rust provider exports {PROBE}"))?;
        let input = canonical_command_input(probe, OBSERVE, vec![])?;
        Ok(Self {
            runtime,
            checkpoints: PromiseCheckpointServer::start().await?,
            input,
        })
    }

    async fn owner(&self, key: ParsedAgentKey) -> anyhow::Result<Owner> {
        let executor = &self.runtime.executor;
        let mut env = self.checkpoints.agent_env("MIDDLEWARE");
        env.insert("TERM".into(), OWNER_TERM.into());
        let id = executor
            .start_agent_with(&self.runtime.caller.id, key.clone(), env, vec![])
            .await?;
        let fingerprint = executor.get_worker_metadata(&id).await?.fingerprint;
        Ok(Owner {
            key,
            id,
            fingerprint,
        })
    }

    fn start_probe(&self, owner: &Owner, key: &IdempotencyKey, env: EnvOverlay) -> ProbeCall {
        let executor = self.runtime.executor.clone();
        let id = owner.id.clone();
        let fingerprint = owner.fingerprint;
        let key = key.clone();
        let caller = callers::account(self.runtime.context.account_id);
        let input = self.input.clone();
        tokio::spawn(async move {
            executor
                .invoke_external_tool_with_env_overlay(
                    id.environment_id,
                    &id.agent_id,
                    fingerprint,
                    key,
                    ToolName::try_from(PROBE).unwrap(),
                    vec![OBSERVE.into()],
                    input,
                    InvocationContextStack::fresh(),
                    caller,
                    None,
                    env,
                )
                .await
                .map(|output| output.result)
        })
    }

    async fn observe_primary(&self, owner: &Owner) -> anyhow::Result<Observation> {
        within(
            CALL_TIMEOUT,
            "primary probe to return without an overlay",
            self.runtime.executor.invoke_and_await_typed(
                &self.runtime.caller,
                &owner.key,
                "observe_env_overlay",
                data_value!(),
            ),
        )
        .await?
    }

    async fn reach_layer(&mut self, columns: &str) -> anyhow::Result<OplogIndex> {
        Ok(self
            .checkpoints
            .reach(&format!("{LAYER}-{columns}"))
            .await?
            .oplog_index)
    }

    async fn release_layers(
        &mut self,
        owner: &Owner,
        outer: OplogIndex,
        columns: &str,
    ) -> anyhow::Result<()> {
        self.runtime
            .executor
            .complete_promise_at(&owner.id, outer)
            .await?;
        let inner = self.reach_layer(columns).await?;
        self.runtime
            .executor
            .complete_promise_at(&owner.id, inner)
            .await?;
        Ok(())
    }

    async fn recorded_chains(&self, owner: &Owner) -> anyhow::Result<BTreeSet<RecordedChain>> {
        let oplog = self.runtime.executor.committed_oplog(&owner.id).await?;
        Ok(oplog
            .entity_starts(PublicAgentEntityKind::Tool, PROBE)
            .into_iter()
            .map(|entry| {
                let PublicOplogEntryAttribution::Entity(context) = &entry.attribution else {
                    unreachable!("entity_starts selects entity attribution");
                };
                assert_eq!(
                    oplog.call(entry.oplog_index).terminal_count(),
                    1,
                    "probe start {} must have exactly one terminal",
                    entry.oplog_index
                );
                std::iter::once(&context.invocation)
                    .chain(&context.ancestors)
                    .map(|invocation| invocation.env_overlay.clone())
                    .collect()
            })
            .collect())
    }
}

fn overlay(entries: &[(&str, &str)]) -> EnvOverlay {
    entries
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn recorded(env: EnvOverlay) -> RecordedChain {
    vec![Some(env.into_iter().collect()); 3]
}

async fn probe_result(call: ProbeCall) -> anyhow::Result<Observation> {
    let result = within(CALL_TIMEOUT, "env overlay probe to return", call).await???;
    let AgentInvocationResult::ExternalTool { result: Ok(result) } = result else {
        anyhow::bail!("expected a successful {PROBE} result, got {result:?}");
    };
    let value = result
        .result
        .ok_or_else(|| anyhow::anyhow!("{PROBE} returned no value"))?;
    Observation::from_value(&value.into_parts().1).map_err(|error| anyhow::anyhow!("{error:?}"))
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn nested_calls_of_two_serial_owners_inherit_only_their_own_overlay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut fixture = OverlayFixture::start(deps, last_unique_id, provider, caller, SERIAL).await?;
    let owner = fixture
        .owner(agent_key!("EnvOverlayCaller", "env-overlay"))
        .await?;
    let other = fixture
        .owner(agent_key!("EnvOverlayCaller", "env-overlay-other"))
        .await?;
    let primary = fixture.observe_primary(&owner).await?;
    let first_env = overlay(&[
        ("COLUMNS", "80"),
        ("TERM", "xterm-256color"),
        ("GOLEM_AGENT_ID", "spoofed"),
    ]);

    let first = fixture.start_probe(&owner, &IdempotencyKey::fresh(), first_env.clone());
    let first_outer = fixture.reach_layer("80").await?;
    let second = fixture.start_probe(
        &other,
        &IdempotencyKey::fresh(),
        overlay(&[("COLUMNS", "132"), ("LINES", "50")]),
    );
    let second_outer = fixture.reach_layer("132").await?;
    fixture.release_layers(&owner, first_outer, "80").await?;
    let first_observed = probe_result(first).await?;
    let primary_after = fixture.observe_primary(&owner).await?;
    fixture.release_layers(&other, second_outer, "132").await?;
    let second_observed = probe_result(second).await?;

    assert_eq!(primary, owner.expected(OWNER_TERM, None, None));
    assert_eq!(
        primary_after, primary,
        "completed calls leave no overlay in the primary instance"
    );
    assert_eq!(
        first_observed,
        owner.expected("xterm-256color", Some("80"), None),
        "the overlay replaces owner variables but never Golem variables"
    );
    assert_eq!(
        second_observed,
        other.expected(OWNER_TERM, Some("132"), Some("50"))
    );
    assert_eq!(
        fixture.recorded_chains(&owner).await?,
        BTreeSet::from([vec![None; 3], recorded(first_env)]),
        "the two middleware layers and the leaf record the invocation overlay, never the primary chain"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn env_overlay_survives_an_executor_restart_inside_the_outer_layer(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = OverlayFixture::start(deps, last_unique_id, provider, caller, SERIAL).await?;
    let owner = fixture
        .owner(agent_key!("EnvOverlayCaller", "env-overlay-restart"))
        .await?;
    let key = IdempotencyKey::fresh();
    let env = overlay(&[("COLUMNS", RECOVERY_COLUMNS)]);
    let (mut fixture, outer) = restart_during_outer_layer(fixture, &owner, &key, &env).await?;
    let resumed = fixture.start_probe(&owner, &key, env.clone());
    fixture
        .release_layers(&owner, outer, RECOVERY_COLUMNS)
        .await?;

    let expected = owner.expected(OWNER_TERM, Some(RECOVERY_COLUMNS), None);
    assert_eq!(probe_result(resumed).await?, expected);
    assert_eq!(
        probe_result(fixture.start_probe(&owner, &key, env.clone())).await?,
        expected,
        "the same request returns its recorded result"
    );
    assert!(
        fixture.checkpoints.try_next().is_none(),
        "reading the recorded result does not announce another checkpoint"
    );
    assert_eq!(
        fixture.recorded_chains(&owner).await?,
        BTreeSet::from([recorded(env)])
    );
    let conflict = within(
        CALL_TIMEOUT,
        "same-key probe with a changed overlay to be refused",
        fixture.start_probe(&owner, &key, overlay(&[("COLUMNS", "100")])),
    )
    .await??;
    // The internal executor API represents this rejection as InvalidRequest with a detail code.
    assert!(
        matches!(&conflict, Err(WorkerExecutorError::InvalidRequest { details }) if details.starts_with("IdempotencyConflict:")),
        "expected an idempotency conflict, got {conflict:?}"
    );
    Ok(())
}

async fn restart_during_outer_layer(
    mut fixture: OverlayFixture,
    owner: &Owner,
    key: &IdempotencyKey,
    env: &EnvOverlay,
) -> anyhow::Result<(OverlayFixture, OplogIndex)> {
    let interrupted = fixture.start_probe(owner, key, env.clone());
    let outer = reach_awaiting_promise(
        &mut fixture.checkpoints,
        &fixture.runtime.executor,
        &owner.id.agent_id,
        &format!("{LAYER}-{RECOVERY_COLUMNS}"),
    )
    .await?;
    fixture.runtime.executor = fixture
        .runtime
        .executor
        .abort_and_restart(interrupted, Teardown::Drop)
        .await?;
    Ok((fixture, outer.oplog_index))
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_primary_call_during_an_overlaid_invocation_does_not_see_its_overlay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut fixture =
        OverlayFixture::start(deps, last_unique_id, provider, caller, CONCURRENT).await?;
    let owner = fixture
        .owner(agent_key!(
            "OverlappingEnvOverlayCaller",
            "primary-during-overlay"
        ))
        .await?;
    let overlaid = fixture.start_probe(
        &owner,
        &IdempotencyKey::fresh(),
        overlay(&[("COLUMNS", "80"), ("LINES", "24")]),
    );
    let outer = fixture.reach_layer("80").await?;

    let primary = fixture.observe_primary(&owner).await?;
    assert!(
        !overlaid.is_finished(),
        "the overlaid invocation still waits in its outer layer"
    );
    fixture.release_layers(&owner, outer, "80").await?;
    let overlaid = probe_result(overlaid).await?;
    let primary_after = fixture.observe_primary(&owner).await?;

    assert_eq!(primary, owner.expected(OWNER_TERM, None, None));
    assert_eq!(overlaid, owner.expected(OWNER_TERM, Some("80"), Some("24")));
    assert_eq!(
        primary_after, primary,
        "the primary keeps no overlay after the tool returns"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn concurrent_overlaid_invocations_of_one_agent_keep_their_own_overlays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut fixture =
        OverlayFixture::start(deps, last_unique_id, provider, caller, CONCURRENT).await?;
    let owner = fixture
        .owner(agent_key!("OverlappingEnvOverlayCaller", "two-overlays"))
        .await?;
    let first_env = overlay(&[("COLUMNS", "80"), ("TERM", "xterm-256color")]);
    let second_env = overlay(&[("COLUMNS", "132"), ("LINES", "50")]);

    let first = fixture.start_probe(&owner, &IdempotencyKey::fresh(), first_env.clone());
    let first_outer = fixture.reach_layer("80").await?;
    let second = fixture.start_probe(&owner, &IdempotencyKey::fresh(), second_env.clone());
    let second_outer = fixture.reach_layer("132").await?;
    fixture.release_layers(&owner, second_outer, "132").await?;
    let second_observed = probe_result(second).await?;
    assert!(
        !first.is_finished(),
        "the second invocation returns while the first waits in its outer layer"
    );
    fixture.release_layers(&owner, first_outer, "80").await?;
    let first_observed = probe_result(first).await?;
    let primary = fixture.observe_primary(&owner).await?;

    assert_eq!(
        first_observed,
        owner.expected("xterm-256color", Some("80"), None)
    );
    assert_eq!(
        second_observed,
        owner.expected(OWNER_TERM, Some("132"), Some("50"))
    );
    assert_eq!(primary, owner.expected(OWNER_TERM, None, None));
    assert_eq!(
        fixture.recorded_chains(&owner).await?,
        BTreeSet::from([vec![None; 3], recorded(first_env), recorded(second_env)]),
        "each call chain records only its own overlay at all three depths"
    );
    Ok(())
}
