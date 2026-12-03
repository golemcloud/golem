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

use crate::Tracing;
use golem_common::model::agent::AgentConfigEntryDto;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::card::{PolymorphicPermissionPattern, parse_polymorphic_permission};
use golem_common::model::component::{AgentTypeProvisionConfigUpdate, ConfigBindingDto};
use golem_common::model::oplog::OplogIndex;
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::{SETTLE_TIMEOUT, TestDsl};
use golem_worker_executor_test_utils::{
    EmulatedRegistryService, EmulatedWorkerService, LastUniqueId, PrecompiledComponent,
    TestContext, TestExecutorOverrides, WorkerExecutorTestDependencies, WorkerServiceOptions,
    initial_card, start_with_overrides,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("permissions_effect")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

#[test]
#[timeout("120s")]
async fn effect_static_config_captures_survive_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("permissions_effect")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::PublicOplogEntry;

    let corpus: Value =
        serde_json::from_str(include_str!("../../test-data/config-conformance/v1.json"))?;
    let reference = &corpus["reference"];
    let agent_type = "EffectStaticDefaultsAgent";
    let entries = |layer: &str| {
        reference[layer]
            .as_object()
            .unwrap()
            .iter()
            .map(|(path, value)| AgentConfigEntryDto {
                path: vec![path.clone()],
                value: value.clone().into(),
            })
            .collect()
    };
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, TestExecutorOverrides::default()).await?;
    let mut component = executor
        .component_dep(&context.default_environment_id, component)
        .with_agent_config(agent_type, entries("deployment"))
        .store()
        .await?;
    let agent_id = agent_key!(agent_type, "creation");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::new(),
            entries("creation"),
        )
        .await?;
    let deployed_agent_id = agent_key!(agent_type, "deployment");
    let deployed_worker_id = executor
        .start_agent(&component.id, deployed_agent_id.clone())
        .await?;
    let mut expected_deployment = reference["expectedDeploymentRead"].clone();
    let mut expected_creation = reference["expectedRead"].clone();
    for expected in [&mut expected_deployment, &mut expected_creation] {
        expected["choice"] = corpus["staticCases"][0]["expected"]["choice"].clone();
    }
    let reads = [
        (&deployed_agent_id, &expected_deployment),
        (&agent_id, &expected_creation),
    ];
    for (id, expected) in reads {
        for method in ["constructorRead", "read"] {
            let actual = executor
                .invoke_and_await_agent(&component, id, method, data_value!())
                .await?
                .into_typed::<String>()?;
            assert_eq!(&serde_json::from_str::<Value>(&actual)?, expected);
        }
    }
    executor
        .wait_for_snapshot_after(&worker_id, OplogIndex::INITIAL, SETTLE_TIMEOUT)
        .await?;
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(executor);
    let executor = start_with_overrides(deps, &context, TestExecutorOverrides::default()).await?;
    for (id, expected) in reads {
        for method in ["constructorRead", "read"] {
            let actual = executor
                .invoke_and_await_agent(&component, id, method, data_value!())
                .await?
                .into_typed::<String>()?;
            assert_eq!(&serde_json::from_str::<Value>(&actual)?, expected);
        }
    }
    let mut current_expected = expected_deployment.clone();
    for (label, count, config) in [
        (
            "new-revision",
            0,
            Some(vec![ConfigBindingDto {
                path: vec!["settings".into()],
                value: json!({"label":"new-revision", "count":0}).into(),
                origins: None,
            }]),
        ),
        ("new-revision", 0, None),
        ("code-default", 31, Some(vec![])),
    ] {
        let retained_expected = current_expected.clone();
        component = executor
            .update_component_with(
                &component.id,
                component.revision,
                None,
                Some(BTreeMap::from([(
                    AgentTypeName(agent_type.into()),
                    AgentTypeProvisionConfigUpdate {
                        config,
                        ..Default::default()
                    },
                )])),
                vec![],
            )
            .await?;
        current_expected["settings"] = json!({"label":label, "count":count});
        for ((id, expected, retained), worker) in [
            (&deployed_agent_id, &current_expected, &retained_expected),
            (&agent_id, &expected_creation, &expected_creation),
        ]
        .into_iter()
        .zip([&deployed_worker_id, &worker_id])
        {
            executor
                .auto_update_worker(worker, component.revision, false)
                .await?;
            let actual = executor
                .invoke_and_await_agent(&component, id, "freshRead", data_value!())
                .await?
                .into_typed::<String>()?;
            assert_eq!(&serde_json::from_str::<Value>(&actual)?, expected);
            for method in ["read", "constructorRead"] {
                let actual = executor
                    .invoke_and_await_agent(&component, id, method, data_value!())
                    .await?
                    .into_typed::<String>()?;
                assert_eq!(&serde_json::from_str::<Value>(&actual)?, retained);
            }
            assert_eq!(
                executor
                    .get_worker_metadata(worker)
                    .await?
                    .component_revision,
                component.revision
            );
        }
    }
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(executor);
    let executor = start_with_overrides(deps, &context, TestExecutorOverrides::default()).await?;
    for (id, expected) in [
        (&deployed_agent_id, &current_expected),
        (&agent_id, &expected_creation),
    ] {
        for method in ["freshRead", "read", "constructorRead"] {
            let actual = executor
                .invoke_and_await_agent(&component, id, method, data_value!())
                .await?
                .into_typed::<String>()?;
            assert_eq!(&serde_json::from_str::<Value>(&actual)?, expected);
        }
    }
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    for entry in &oplog {
        if let PublicOplogEntry::Start(_) = &entry.entry {
            assert!(
                oplog.iter().any(|terminal| matches!(
                    &terminal.entry,
                    PublicOplogEntry::End(end) if end.start_index == entry.oplog_index
                )),
                "config call at {} must be settled",
                entry.oplog_index
            );
        }
    }
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
            .count(),
        17
    );
    Ok(())
}

fn permission(pattern: &str) -> PolymorphicPermissionPattern {
    parse_polymorphic_permission(pattern).expect("valid test permission")
}

fn probe(wallet_kinds: &[&str], inspect_allowed: bool) -> Value {
    json!({ "walletKinds": wallet_kinds, "inspectAllowed": inspect_allowed, "scopeExpiresAt": null })
}

/// A derived card has the derived grant and its own expiry, and a template card derives.
fn assert_derivation(result: &Value) {
    let inspect_grant = json!({
        "class": "card", "owner": "*", "recipient": "*", "verb": "inspect", "resourceId": "*"
    });
    assert_eq!(
        result["derivedView"],
        json!({
            "lowerPositive": [inspect_grant],
            "lowerNegative": [],
            "upperPositive": [inspect_grant],
            "upperNegative": [],
        }),
        "{result:#}"
    );
    assert_eq!(result["childParentMatches"], json!(true), "{result:#}");
    assert_eq!(result["childExpires"], json!(true), "{result:#}");
    assert_eq!(result["isoChildExpires"], json!(true), "{result:#}");
    assert_eq!(result["cardExpires"], json!(false), "{result:#}");
    assert_eq!(result["templateDerive"], json!("ok"), "{result:#}");
    assert_eq!(result["walletKinds"], json!(["Template"]), "{result:#}");
}

/// A scope card reaches the callee per call and as the default scope, the callee holds no scope
/// after the scope ends, and the scope card stays usable.
fn assert_scope(result: &Value) {
    assert_eq!(
        result["calleeBefore"],
        probe(&["Template"], false),
        "{result:#}"
    );
    assert_eq!(
        result["calleePerCallScope"],
        probe(&["Scope", "Template"], true),
        "{result:#}"
    );
    assert_eq!(
        result["calleeDefaultScope"],
        probe(&["Scope", "Template"], true),
        "{result:#}"
    );
    assert_eq!(
        result["calleeAfterScope"],
        probe(&["Template"], false),
        "{result:#}"
    );
    assert_eq!(result["scopeCardStillUsable"], json!(true), "{result:#}");

    assert_eq!(result["scopeExpiresAt"], Value::Null, "{result:#}");
}

/// An expiring card keeps its expiry when it is installed on the caller and when it scopes a call.
fn assert_expiry(result: &Value) {
    let expiring = result["expiringExpiresAt"].clone();
    assert!(expiring.is_string(), "{result:#}");
    let expires_in = result["expiringExpiresInSeconds"]
        .as_f64()
        .expect("expiry in seconds");
    assert!((3500.0..=3700.0).contains(&expires_in), "{result:#}");
    assert_eq!(
        result["walletKindsAfterSelfInstall"],
        json!(["Concrete", "Template"]),
        "{result:#}"
    );
    assert_eq!(result["installedOnSelfExpiresAt"], expiring, "{result:#}");
    assert_eq!(result["expiringScopeExpiresAt"], expiring, "{result:#}");
    assert_eq!(
        result["calleeExpiringScope"],
        json!({
            "walletKinds": ["Scope", "Template"],
            "inspectAllowed": true,
            "scopeExpiresAt": expiring,
        }),
        "{result:#}"
    );
}

/// An installed card reaches the callee and cannot move again.
fn assert_install(result: &Value) {
    assert_eq!(
        result["calleeAfterInstall"],
        probe(&["Concrete", "Template"], true),
        "{result:#}"
    );
    assert_eq!(
        result["installedCardMoved"],
        json!("PermissionsHostError"),
        "{result:#}"
    );
}

/// The callee receives a template card but cannot send it on.
fn assert_template_transfer(result: &Value) {
    assert_eq!(
        result["calleeReceivedTemplate"],
        json!({ "template": true, "concrete": false }),
        "{result:#}"
    );
    assert_eq!(
        result["templateSent"],
        json!("PermissionsHostError"),
        "{result:#}"
    );
}

/// Revoking the cards removes them from the callee, and a revoked card cannot be used.
fn assert_revoke(result: &Value) {
    assert_eq!(result["revokedCount"], json!(4), "{result:#}");
    assert_eq!(
        result["revokedCardReuse"],
        json!("PermissionsHostError"),
        "{result:#}"
    );
    assert_eq!(
        result["calleeAfterRevoke"],
        probe(&["Template"], false),
        "{result:#}"
    );
}

/// A call with a released scope card, an install for another recipient and an account-holder
/// operation are refused.
fn assert_refusals(result: &Value) {
    assert_eq!(
        result["releasedScopeCall"],
        json!("ScopeCardUnavailableError"),
        "{result:#}"
    );
    assert_eq!(
        result["recipientMismatch"],
        json!("install-recipient-mismatch"),
        "{result:#}"
    );
    assert_eq!(
        result["accountHolder"],
        json!("not-permitted"),
        "{result:#}"
    );
}

#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn effect_sdk_manages_permission_cards_end_to_end(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("permissions_effect")] permissions_effect: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let registry = EmulatedRegistryService::start().await?;
    let worker_service = EmulatedWorkerService::start(WorkerServiceOptions::default()).await?;
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::default()
            .with_registry(&registry)
            .with_worker_service(&worker_service),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, permissions_effect)
        .unique()
        .grant(
            "EffectPermissionCaller",
            [
                permission("card(*) @ * : derive : *"),
                permission("card(*) @ * : inspect : *"),
                permission("card(*) @ * : revoke : *"),
                permission("card(*) @ * : install : *"),
            ],
        )
        .without_default_host_permissions("EffectPermissionCallee")
        .store()
        .await?;
    for agent_type in ["EffectPermissionCaller", "EffectPermissionCallee"] {
        registry.add_card(initial_card(&component, agent_type)?);
    }

    let caller = agent_key!("EffectPermissionCaller", "caller");
    let callee_name = "callee";
    let callee = agent_key!("EffectPermissionCallee", callee_name);
    let caller_worker = executor.start_agent(&component.id, caller.clone()).await?;
    let callee_worker = executor.start_agent(&component.id, callee.clone()).await?;

    let result = executor
        .invoke_and_await_agent(&component, &caller, "run", data_value!(callee_name))
        .await?
        .into_typed::<String>()?;
    let result: Value = serde_json::from_str(&result)?;

    assert_derivation(&result);
    assert_scope(&result);
    assert_expiry(&result);
    assert_install(&result);
    assert_revoke(&result);
    assert_refusals(&result);

    let stale = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "staleScopeCall",
            data_value!(callee_name),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(stale, "RpcCallError:denied");

    assert_template_transfer(&result);

    let targets: Vec<_> = worker_service
        .card_transfers()
        .iter()
        .map(|transfer| transfer.target_agent_id)
        .collect();
    assert_eq!(
        targets,
        vec![callee_worker.agent_id, caller_worker.agent_id],
        "the installed card reaches the callee and the self-installed card reaches the caller"
    );

    let denied = executor
        .invoke_and_await_agent(&component, &callee, "deriveWithoutAuthority", data_value!())
        .await?
        .into_typed::<String>()?;
    assert_eq!(denied, "not-permitted");

    executor.check_oplog_is_queryable(&caller_worker).await?;
    executor.check_oplog_is_queryable(&callee_worker).await?;
    Ok(())
}
