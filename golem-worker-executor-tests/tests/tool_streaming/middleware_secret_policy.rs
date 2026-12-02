// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

//! Duplicate secret-policy middleware occurrences keep their own secret authority, isolated from
//! the leaf tool, across crashes and a changed deployment.

use super::support::{
    RustMiddleware, SecretPolicyEvidence, SecretPolicyObservation, agent_type_owner,
    chain_occurrences_mut, empty_middleware_parameters, environment_string_secret,
    extracted_metadata, rust_provider_deployment, secret_policy_middleware_parameters,
};
use super::*;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::host_functions::host_response_from_typed_schema_value;
use golem_common::model::oplog::payload::HostResponse;
use golem_test_framework::oplog::{Calls, OplogRules, OplogView, Terminals};
use test_r::test;

/// The agent type of the Rust caller whose tool calls pass the secret-policy chain.
const SECRET_POLICY_AGENT_TYPE: &str = "ToolSecretCaller";
/// The tool that the secret-policy chain wraps.
const SECRET_POLICY_TOOL: &str = "secret-policy-probe";
/// The middleware whose occurrences read and reveal secrets as their policy allows.
const POLICY_MIDDLEWARE: &str = "streaming-secret-policy-audit";
/// The universal middleware at the outside of the chain.
const UNIVERSAL_POLICY_MIDDLEWARE: &str = "streaming-universal-secret-policy-audit";
/// The plaintext of the environment secret `toolSecret`.
const SECRET_PLAINTEXT: &str = "gol606-runtime-secret";

/// The executor with the secret set and the chain `universal`, `restricted`, `allowed`
/// deployed for [`SECRET_POLICY_AGENT_TYPE`].
struct SecretPolicyChain {
    environment: Arc<TestEnvironmentStateService>,
    executor: TestWorkerExecutor,
    caller: ComponentDto,
    middleware: RustMiddleware,
    original_deployment: ToolDeploymentState,
}

impl SecretPolicyChain {
    fn deploy(&self, deployment: ToolDeploymentState) {
        self.environment.set_tool_deployment(
            self.executor.context.default_environment_id,
            self.caller.id,
            self.caller.revision,
            Some(deployment),
        );
    }
}

/// The guest-visible result and the agent of the invocation that a deployment change and two
/// crashes interrupt.
struct PinnedInvocation {
    worker_id: OwnedAgentId,
    evidence: SecretPolicyEvidence,
}

/// Sets the secret, starts the executor, stores provider, caller and middleware in this order,
/// and deploys the chain: the universal occurrence reads all secrets and reveals none, the
/// `restricted` one reads and reveals none, the `allowed` one reads and reveals all.
async fn deploy_secret_policy_chain(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
) -> anyhow::Result<SecretPolicyChain> {
    let context = TestContext::new(last_unique_id);
    let environment = Arc::new(TestEnvironmentStateService::default());
    environment.set_agent_secret(environment_string_secret(
        context.default_environment_id,
        "toolSecret",
        SECRET_PLAINTEXT,
    ));
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::default().with_environment_state(&environment),
    )
    .await?;
    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
        .store()
        .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let middleware = RustMiddleware::store(
        &executor,
        &context.default_environment_id,
        deps,
        "golem-it:tool-streaming-secret-policy-middleware",
    )
    .await?;
    let provider_metadata = extracted_metadata(deps, &provider.wasm_name).await?;
    let definition = middleware.definition(POLICY_MIDDLEWARE);
    let universal_definition = middleware.definition(UNIVERSAL_POLICY_MIDDLEWARE);
    let mut deployment = rust_provider_deployment(
        context.account_id,
        &provider_component,
        provider_metadata.tools,
    )
    .bound_to(SECRET_POLICY_AGENT_TYPE)
    .build();
    middleware.install_with_for(
        &mut deployment,
        SECRET_POLICY_AGENT_TYPE,
        SECRET_POLICY_TOOL,
        vec![
            (
                UNIVERSAL_POLICY_MIDDLEWARE,
                empty_middleware_parameters(universal_definition),
            ),
            (
                POLICY_MIDDLEWARE,
                secret_policy_middleware_parameters(definition, "restricted"),
            ),
            (
                POLICY_MIDDLEWARE,
                secret_policy_middleware_parameters(definition, "allowed"),
            ),
        ],
    );
    let occurrences = chain_occurrences_mut(
        &mut deployment,
        &agent_type_owner(SECRET_POLICY_AGENT_TYPE),
        SECRET_POLICY_TOOL,
    );
    occurrences[0].secret_keys_readable = SecretKeyScope::All;
    occurrences[0].secret_keys_revealable = SecretKeyScope::Keys(Default::default());
    occurrences[1].secret_keys_readable = SecretKeyScope::Keys(Default::default());
    occurrences[1].secret_keys_revealable = SecretKeyScope::Keys(Default::default());
    occurrences[2].secret_keys_readable = SecretKeyScope::All;
    occurrences[2].secret_keys_revealable = SecretKeyScope::All;
    let original_deployment = deployment.clone();
    environment.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    Ok(SecretPolicyChain {
        environment,
        executor,
        caller: caller_component,
        middleware,
        original_deployment,
    })
}

/// The original chain with swapped policies: `changed-first` reads and reveals all, and
/// `changed-second` reads and reveals none.
fn changed_secret_policy(chain: &SecretPolicyChain) -> ToolDeploymentState {
    let definition = chain.middleware.definition(POLICY_MIDDLEWARE);
    let mut changed = chain.original_deployment.clone();
    let changed_occurrences = chain_occurrences_mut(
        &mut changed,
        &agent_type_owner(SECRET_POLICY_AGENT_TYPE),
        SECRET_POLICY_TOOL,
    );
    changed_occurrences[1].parameters =
        secret_policy_middleware_parameters(definition, "changed-first");
    changed_occurrences[1].secret_keys_readable = SecretKeyScope::All;
    changed_occurrences[1].secret_keys_revealable = SecretKeyScope::All;
    changed_occurrences[2].parameters =
        secret_policy_middleware_parameters(definition, "changed-second");
    changed_occurrences[2].secret_keys_readable = SecretKeyScope::Keys(Default::default());
    changed_occurrences[2].secret_keys_revealable = SecretKeyScope::Keys(Default::default());
    changed
}

/// Starts `inspect_secret_policy`, parks it before the first secret access, deploys the changed
/// policy, then crashes the agent before the access and again after the forward.
async fn drive_pinned_invocation_through_two_crashes(
    chain: &SecretPolicyChain,
    promises: &mut PromiseCheckpointServer,
    agent_id: &ParsedAgentKey,
) -> anyhow::Result<PinnedInvocation> {
    let executor = &chain.executor;
    let worker_id = executor
        .start_agent_with(
            &chain.caller.id,
            agent_id.clone(),
            promises.agent_env("MIDDLEWARE"),
            Vec::new(),
        )
        .await?;
    let invocation = executor.invoke_and_await_agent(
        &chain.caller,
        agent_id,
        "inspect_secret_policy",
        data_value!(),
    );
    tokio::pin!(invocation);
    let checkpoint = tokio::select! {
        result = invocation.as_mut() => panic!("secret policy invocation settled before checkpoint: {result:?}"),
        checkpoint = promises.reach("secret-policy-before-access") => checkpoint?,
    };
    executor
        .wait_for_status(&worker_id, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;

    chain.deploy(changed_secret_policy(chain));
    executor.simulated_crash(&worker_id).await?;
    executor
        .complete_promise_at(&worker_id, checkpoint.oplog_index)
        .await?;
    let after_forward = promises.reach("secret-policy-after-forward").await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;
    executor.simulated_crash(&worker_id).await?;
    executor
        .complete_promise_at(&worker_id, after_forward.oplog_index)
        .await?;
    let evidence = within(
        SETTLE_TIMEOUT,
        "pinned secret-policy invocation completes after restart",
        invocation,
    )
    .await??
    .into_typed::<SecretPolicyEvidence>()?;
    Ok(PinnedInvocation {
        worker_id,
        evidence,
    })
}

/// The pinned invocation observes the original policy of each occurrence.
fn assert_pinned_invocation_uses_original_policy(evidence: &SecretPolicyEvidence) {
    assert!(
        evidence.leaf_revealed,
        "leaf authority must remain independent"
    );
    assert_eq!(evidence.middleware.len(), 3);
    let observation = |label: &str| {
        evidence
            .middleware
            .iter()
            .find(|observation| observation.label == label)
            .unwrap()
    };
    let restricted = observation("restricted");
    assert_eq!(
        restricted,
        &SecretPolicyObservation {
            label: "restricted".to_string(),
            config_resolved: false,
            configured_secret_revealed: false,
            input_secret_revealed: false,
        }
    );
    let allowed = observation("allowed");
    assert_eq!(
        allowed,
        &SecretPolicyObservation {
            label: "allowed".to_string(),
            config_resolved: true,
            configured_secret_revealed: true,
            input_secret_revealed: true,
        }
    );
    let universal = observation("universal");
    assert_eq!(
        universal,
        &SecretPolicyObservation {
            label: "universal".to_string(),
            config_resolved: true,
            configured_secret_revealed: false,
            input_secret_revealed: false,
        }
    );
    // Together these observations exercise all four operation shapes independently: restricted
    // hold/pass, universal resolve-without-reveal, leaf reveal of a received handle, and the
    // allowed occurrence's resolve-plus-reveal.
    assert!(!restricted.config_resolved && evidence.leaf_revealed);
    assert!(universal.config_resolved && !universal.configured_secret_revealed);
    assert!(allowed.config_resolved && allowed.configured_secret_revealed);
}

/// Each config and reveal host call of the middleware has one terminal after the crashes.
/// Returns the oplog indexes of the reveal `Start`s.
fn assert_secret_host_calls_replay_once(
    replayed_oplog: &[PublicOplogEntryWithIndex],
) -> BTreeSet<OplogIndex> {
    let host_starts = |function_fragment: &str| {
        replayed_oplog
            .iter()
            .filter(|entry| {
                matches!(
                    &entry.entry,
                    PublicOplogEntry::Start(start)
                        if start.function_name.contains(function_fragment)
                ) && matches!(
                    &entry.attribution,
                    PublicOplogEntryAttribution::Entity(entity)
                        if entity.invocation.entity.kind == PublicAgentEntityKind::ToolMiddleware
                )
            })
            .collect::<Vec<_>>()
    };
    let config_starts = host_starts("config");
    let reveal_starts = host_starts("reveal");
    assert_eq!(config_starts.len(), 3, "one config call per occurrence");
    assert_eq!(
        reveal_starts.len(),
        5,
        "restricted input, universal configured/input, and allowed configured/input reveals"
    );
    let reveal_start_indices = reveal_starts
        .iter()
        .map(|entry| entry.oplog_index)
        .collect::<BTreeSet<_>>();
    OplogRules::of(replayed_oplog)
        .calls(Calls::matching(
            "middleware config and reveal host calls",
            |entry, start| {
                (start.function_name.contains("config") || start.function_name.contains("reveal"))
                    && matches!(
                        &entry.attribution,
                        PublicOplogEntryAttribution::Entity(entity)
                            if entity.invocation.entity.kind == PublicAgentEntityKind::ToolMiddleware
                    )
            },
        ))
        .each_has(Terminals::exactly(1))
        .check();
    reveal_start_indices
}

/// A fresh invocation observes the changed policy of each occurrence.
async fn assert_fresh_invocation_uses_changed_policy(
    chain: &SecretPolicyChain,
    agent_id: &ParsedAgentKey,
) -> anyhow::Result<()> {
    let fresh = within(
        SETTLE_TIMEOUT,
        "fresh secret-policy invocation uses the changed deployment",
        chain.executor.invoke_and_await_agent(
            &chain.caller,
            agent_id,
            "inspect_secret_policy",
            data_value!(),
        ),
    )
    .await??
    .into_typed::<SecretPolicyEvidence>()?;
    assert!(fresh.leaf_revealed);
    assert_eq!(
        fresh.middleware,
        vec![
            SecretPolicyObservation {
                label: "changed-second".to_string(),
                config_resolved: false,
                configured_secret_revealed: false,
                input_secret_revealed: false,
            },
            SecretPolicyObservation {
                label: "changed-first".to_string(),
                config_resolved: true,
                configured_secret_revealed: true,
                input_secret_revealed: true,
            },
            SecretPolicyObservation {
                label: "universal".to_string(),
                config_resolved: true,
                configured_secret_revealed: false,
                input_secret_revealed: false,
            },
        ]
    );
    Ok(())
}

/// Every reveal response of the pinned invocation records the calling agent, and no public
/// rendering of the oplog holds the plaintext.
fn assert_reveal_audits_keep_owner_without_plaintext(
    public_oplog: &[PublicOplogEntryWithIndex],
    worker_id: &OwnedAgentId,
    reveal_start_indices: &BTreeSet<OplogIndex>,
) -> anyhow::Result<()> {
    let reveal_audits = public_oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::End(end) if reveal_start_indices.contains(&end.start_index) => {
                let response = end
                    .response
                    .clone()
                    .expect("secret reveal response payload");
                let response_json = serde_json::to_string(&response)
                    .expect("serialize public secret reveal response");
                let response = host_response_from_typed_schema_value(
                    "golem::secrets::reveal::reveal",
                    response,
                )
                .expect("decode public secret reveal response");
                let HostResponse::SecretRevealed(response) = response else {
                    panic!("expected secret reveal response")
                };
                Some((response.audit, response_json))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(reveal_audits.len(), reveal_start_indices.len());
    assert!(
        reveal_audits
            .iter()
            .all(|(audit, _)| audit.calling_agent == worker_id.agent_id),
        "every duplicate middleware reveal outcome must retain the calling owner: {reveal_audits:?}"
    );
    let serialized_agent_id = serde_json::to_string(&worker_id.agent_id.to_string())?;
    assert!(
        reveal_audits
            .iter()
            .all(|(_, response)| response.contains(&serialized_agent_id)),
        "every CLI-shaped reveal response must retain the calling owner"
    );
    assert!(
        !format!("{public_oplog:?}").contains(SECRET_PLAINTEXT),
        "public oplog rendering must not contain secret plaintext"
    );
    let cli_shaped = serde_json::to_string(
        &public_oplog
            .iter()
            .map(|entry| {
                serde_json::json!({
                    "index": entry.oplog_index,
                    "attribution": entry.attribution,
                    "entry": entry.entry,
                })
            })
            .collect::<Vec<_>>(),
    )?;
    assert!(
        !cli_shaped.contains(SECRET_PLAINTEXT),
        "CLI-shaped oplog JSON must not contain secret plaintext"
    );
    assert!(
        cli_shaped.contains("toolSecret"),
        "configured-secret reveal audit payloads must retain the canonical config key"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
async fn duplicate_secret_policy_occurrences_are_isolated_from_leaf(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let chain = deploy_secret_policy_chain(last_unique_id, deps, provider, caller).await?;
    let mut promises = PromiseCheckpointServer::start().await?;
    let agent_id = agent_key!(SECRET_POLICY_AGENT_TYPE, "isolated-secret-policy");

    let PinnedInvocation {
        worker_id,
        evidence,
    } = drive_pinned_invocation_through_two_crashes(&chain, &mut promises, &agent_id).await?;
    assert_pinned_invocation_uses_original_policy(&evidence);

    let replayed_oplog = chain
        .executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?;
    let reveal_start_indices = assert_secret_host_calls_replay_once(&replayed_oplog);

    assert_fresh_invocation_uses_changed_policy(&chain, &agent_id).await?;

    let public_oplog = chain
        .executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?;
    assert_reveal_audits_keep_owner_without_plaintext(
        &public_oplog,
        &worker_id,
        &reveal_start_indices,
    )?;
    drop(promises);
    Ok(())
}
