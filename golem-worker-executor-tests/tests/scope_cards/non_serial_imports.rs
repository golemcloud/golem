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

//! The permission-card imports of a `serial = false` agent. The `SharedTally` agent of the
//! `agent_sdk_rust` component runs one import beside a sibling task while the test holds the
//! `End` of the import's terminal durable call. A sibling invocation must progress meanwhile,
//! and the call must keep exactly one `Start`, one `End` and one guest completion marker
//! across a restart, a lost `End` and a dropped guest future.

use super::*;
use test_r::{test, timeout};

const SELF_WALLET: &str = "golem::permissions::wallet::self-wallet";
const SELF_VERSION: &str = "golem::permissions::wallet::self-version";
const INSPECT_DECISION: &str = "golem::permissions::inspect::inspect-card-decision";
const METHOD: &str = "permission_import_with_progress";

macro_rules! permission_import_test {
    ($name:ident, $scenario:literal, $import:literal) => {
        #[test]
        #[timeout("180s")]
        async fn $name(
            last_unique_id: &LastUniqueId,
            deps: &WorkerExecutorTestDependencies,
            #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
            _tracing: &Tracing,
        ) -> anyhow::Result<()> {
            permission_import_scenario($scenario, $import, last_unique_id, deps, guest).await
        }
    };
}

permission_import_test!(card_id_import_live, "live", "card-id");
permission_import_test!(card_id_import_pending_restart, "pending-restart", "card-id");
permission_import_test!(
    card_id_import_completed_restart,
    "completed-restart",
    "card-id"
);
permission_import_test!(card_id_import_dropped, "dropped", "card-id");
permission_import_test!(card_id_import_lost_end, "lost-end", "card-id");

permission_import_test!(inspect_allowed_import_live, "live", "inspect-allowed");
permission_import_test!(
    inspect_allowed_import_pending_restart,
    "pending-restart",
    "inspect-allowed"
);
permission_import_test!(
    inspect_allowed_import_completed_restart,
    "completed-restart",
    "inspect-allowed"
);
permission_import_test!(inspect_allowed_import_dropped, "dropped", "inspect-allowed");
permission_import_test!(
    inspect_allowed_import_lost_liveness_end,
    "lost-end",
    "inspect-allowed"
);
permission_import_test!(
    inspect_allowed_decision_pending_restart,
    "pending-restart",
    "inspect-allowed-decision"
);
permission_import_test!(
    inspect_allowed_decision_lost_end,
    "lost-end",
    "inspect-allowed-decision"
);

permission_import_test!(inspect_denied_import_live, "live", "inspect-denied");
permission_import_test!(
    inspect_denied_import_pending_restart,
    "pending-restart",
    "inspect-denied"
);
permission_import_test!(
    inspect_denied_import_completed_restart,
    "completed-restart",
    "inspect-denied"
);
permission_import_test!(inspect_denied_import_dropped, "dropped", "inspect-denied");
permission_import_test!(inspect_denied_import_lost_end, "lost-end", "inspect-denied");

permission_import_test!(self_wallet_import_live, "live", "self-wallet");
permission_import_test!(
    self_wallet_import_pending_restart,
    "pending-restart",
    "self-wallet"
);
permission_import_test!(
    self_wallet_import_completed_restart,
    "completed-restart",
    "self-wallet"
);
permission_import_test!(self_wallet_import_dropped, "dropped", "self-wallet");
permission_import_test!(self_wallet_import_lost_end, "lost-end", "self-wallet");

permission_import_test!(self_version_import_live, "live", "self-version");
permission_import_test!(
    self_version_import_pending_restart,
    "pending-restart",
    "self-version"
);
permission_import_test!(
    self_version_import_completed_restart,
    "completed-restart",
    "self-version"
);
permission_import_test!(self_version_import_dropped, "dropped", "self-version");
permission_import_test!(self_version_import_lost_end, "lost-end", "self-version");

/// Asserts the `Start`, `End` and completion markers of the calls of `function`: exactly
/// `starts` calls, each with one `End` and no cancellation. The last call gets the guest
/// completion when `terminal` is true; every other call settles without a marker.
#[track_caller]
fn assert_calls(
    history: &[PublicOplogEntryWithIndex],
    function: &str,
    starts: usize,
    terminal: Option<bool>,
) -> Vec<PublicOplogEntryWithIndex> {
    let found = history.starts_of(function);
    assert_eq!(
        found.len(),
        starts,
        "{function} starts:\n{}",
        history.describe()
    );
    for (position, start) in found.iter().enumerate() {
        let call = history.call(start.oplog_index);
        assert_eq!(
            call.ends.len(),
            1,
            "{function} ends:\n{}",
            history.describe()
        );
        assert!(call.cancellations.is_empty());
        let (deliveries, discards) = match terminal {
            Some(dropped) if position + 1 == found.len() => {
                (usize::from(!dropped), usize::from(dropped))
            }
            _ => (0, 0),
        };
        assert_eq!(
            (call.deliveries.len(), call.discards.len()),
            (deliveries, discards),
            "{function} completion markers:\n{}",
            history.describe()
        );
    }
    found.into_iter().cloned().collect()
}

async fn permission_import_scenario(
    scenario: &str,
    import: &str,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    guest: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let inspect_granted = matches!(import, "inspect-allowed" | "inspect-allowed-decision");
    let component = executor
        .component_dep(&context.default_environment_id, guest)
        .unique();
    let component = if inspect_granted {
        component.grant(
            "SharedTally",
            [parse_polymorphic_permission("card(*) @ * : inspect : *")
                .expect("valid card-inspect grant")],
        )
    } else {
        component
    }
    .store()
    .await?;
    let initial_grants = component
        .metadata
        .agent_type_provision_configs
        .get(&AgentTypeName("SharedTally".to_string()))
        .expect("SharedTally has a provision config")
        .initial_permissions
        .lower_positive
        .len();
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;

    let dropping = scenario == "dropped";
    let losing_end = scenario == "lost-end";
    let restarting = scenario == "pending-restart" || losing_end;
    let replaying = scenario == "completed-restart" || dropping;
    // The replay-to-live boundary of a recovery may check the agent's cards. A restart before
    // the import measures that cost, so the restart after it can show that replay of the
    // completed import adds no check of its own.
    let (executor, recovery_checks) = if replaying {
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let before = authority.check_cards_count();
        let executor = executor.restart(Teardown::Drop).await?;
        assert_eq!(
            executor
                .invoke_and_await_agent_by_id(
                    &component,
                    &worker,
                    None,
                    "read_total",
                    data_value!()
                )
                .await?
                .into_typed::<u64>()?,
            0
        );
        let checks = authority.check_cards_count() - before;
        (executor, checks)
    } else {
        (executor, 0)
    };
    let cancel: Option<PromiseId> = if dropping {
        Some(
            executor
                .invoke_and_await_typed(&component, &agent, "create_release", data_value!())
                .await?,
        )
    } else {
        None
    };
    let guest_import = match import {
        "inspect-allowed" | "inspect-allowed-decision" | "inspect-denied" => "inspect",
        import => import,
    };
    let (held, held_function) = match import {
        "card-id" | "inspect-allowed" => (
            HostFunctionName::GolemPermissionsCardLiveness,
            CARD_LIVENESS_FUNCTION,
        ),
        "inspect-allowed-decision" | "inspect-denied" => (
            HostFunctionName::GolemPermissionsInspectDecision,
            INSPECT_DECISION,
        ),
        "self-wallet" => (HostFunctionName::GolemPermissionsSelfWallet, SELF_WALLET),
        "self-version" => (HostFunctionName::GolemPermissionsSelfVersion, SELF_VERSION),
        _ => unreachable!(),
    };
    let expected = match import {
        "card-id" => "id".to_string(),
        "inspect-allowed" | "inspect-allowed-decision" => format!("granted {initial_grants}"),
        "inspect-denied" => "not-permitted".to_string(),
        "self-wallet" => "template".to_string(),
        "self-version" => String::new(),
        _ => unreachable!(),
    };

    let (entered, release) =
        executor.gate_next_oplog_function_end(&worker.agent_id, held, losing_end);
    let mut output = executor.make_worker_log_event_stream(&worker).await?;
    let key = IdempotencyKey::fresh();
    let args = data_value!(cancel.clone(), guest_import.to_string());
    let invocation = executor
        .invocation(&component, METHOD)
        .on_agent(&worker)
        .with_component_id()
        .input(args.clone())?
        .idempotency_key(&key)
        .with_request_key()
        .mode(golem_api_grpc::proto::golem::worker::AgentInvocationMode::Schedule)
        .build()?;
    executor.invoke_agent_session(invocation).await?;
    within(
        GATE_TIMEOUT,
        "the permission import reaches its End",
        entered,
    )
    .await??;
    output
        .wait_for_stdout("permission import sibling task progressed\n", GATE_TIMEOUT)
        .await?;

    executor.commit_oplog(&worker.agent_id).await?;
    let admitted = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let method_start = admitted.method_starts(METHOD)[0].oplog_index;
    let starts = admitted.starts_of(held_function);
    assert_eq!(starts.len(), 1, "{}", admitted.describe());
    let original_start = starts[0].clone();
    let PublicOplogEntry::Start(start) = &original_start.entry else {
        unreachable!()
    };
    assert_eq!(start.invocation_id.map(|id| id.anchor), Some(method_start));
    let held_call = admitted.call(original_start.oplog_index);
    assert_eq!(
        held_call.ends.len(),
        usize::from(!losing_end),
        "the End gate holds the receipt of a written End, and refuses a lost End"
    );
    assert!(held_call.deliveries.is_empty() && held_call.discards.is_empty());
    if matches!(import, "card-id" | "inspect-allowed") {
        assert_calls(&admitted, SELF_WALLET, 1, Some(false));
    }
    if import == "inspect-allowed" {
        assert_calls(&admitted, INSPECT_DECISION, 1, None);
    }

    assert_eq!(
        within(
            GATE_TIMEOUT,
            "a sibling invocation progresses while the import's End is held",
            executor.invoke_and_await_agent_by_id(
                &component,
                &worker,
                None,
                "add_when_released",
                data_value!(Option::<PromiseId>::None, 17u64),
            ),
        )
        .await??
        .into_typed::<u64>()?,
        17u64
    );

    if let Some(cancel) = &cancel {
        executor
            .complete_promise(&component.environment_id, cancel, vec![])
            .await?;
        output
            .wait_for_stdout("permission import future dropped\n", GATE_TIMEOUT)
            .await?;
        let result: Option<String> = within(
            GATE_TIMEOUT,
            "a dropped import returns before its retained call ends",
            executor.invoke_and_await_agent_by_id(
                &component,
                &worker,
                Some(&key),
                METHOD,
                args.clone(),
            ),
        )
        .await??
        .into_typed()?;
        assert_eq!(result, None);
    }

    let checks_at_end = authority.check_cards_count();
    let executor = if restarting {
        executor.restart(Teardown::Drop).await?
    } else {
        executor
    };
    let _ = release.send(());
    let result: Option<String> = within(
        GATE_TIMEOUT,
        "the permission import result",
        executor.invoke_and_await_agent_by_id(
            &component,
            &worker,
            Some(&key),
            METHOD,
            args.clone(),
        ),
    )
    .await??
    .into_typed()?;
    match (&result, import) {
        (None, _) => assert!(dropping),
        (Some(version), "self-version") => {
            assert!(!dropping);
            let (hash_len, generation) = version
                .split_once(' ')
                .expect("the version result has two fields");
            assert_eq!(hash_len, "32");
            generation.parse::<u64>()?;
        }
        (Some(result), _) => {
            assert!(!dropping);
            assert_eq!(result, &expected);
        }
    }
    executor
        .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    if scenario == "live" || dropping || scenario == "completed-restart" {
        assert_eq!(
            authority.check_cards_count(),
            checks_at_end,
            "the call checked its cards before its End; releasing the End checks nothing"
        );
    }

    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    OplogShape::of(&history).assert_settled();
    let held_starts = history.starts_of(held_function);
    assert_eq!(held_starts, vec![&original_start], "{}", history.describe());
    let terminal = Some(dropping);
    let mut recorded = Vec::new();
    match import {
        "card-id" => {
            recorded.extend(assert_calls(&history, SELF_WALLET, 1, Some(false)));
            recorded.extend(assert_calls(&history, CARD_LIVENESS_FUNCTION, 1, terminal));
            assert_calls(&history, INSPECT_DECISION, 0, None);
        }
        "inspect-allowed" | "inspect-allowed-decision" => {
            recorded.extend(assert_calls(&history, SELF_WALLET, 1, Some(false)));
            recorded.extend(assert_calls(&history, INSPECT_DECISION, 1, None));
            recorded.extend(assert_calls(&history, CARD_LIVENESS_FUNCTION, 1, terminal));
            let decision = history.starts_of(INSPECT_DECISION)[0].oplog_index;
            let liveness = history.starts_of(CARD_LIVENESS_FUNCTION)[0].oplog_index;
            assert!(
                history.call(decision).ends[0].oplog_index < liveness,
                "the decision ends before the liveness call starts"
            );
        }
        "inspect-denied" => {
            recorded.extend(assert_calls(&history, SELF_WALLET, 1, Some(false)));
            recorded.extend(assert_calls(&history, INSPECT_DECISION, 1, terminal));
            assert_calls(&history, CARD_LIVENESS_FUNCTION, 0, None);
        }
        "self-wallet" => {
            recorded.extend(assert_calls(&history, SELF_WALLET, 1, terminal));
            assert_calls(&history, CARD_LIVENESS_FUNCTION, 0, None);
        }
        "self-version" => {
            recorded.extend(assert_calls(&history, SELF_VERSION, 1, terminal));
            assert_calls(&history, SELF_WALLET, 0, None);
        }
        _ => unreachable!(),
    }

    if replaying {
        let checks_before_restart = authority.check_cards_count();
        let executor = executor.restart(Teardown::Drop).await?;
        assert_eq!(
            executor
                .invoke_and_await_agent_by_id(
                    &component,
                    &worker,
                    None,
                    "read_total",
                    data_value!()
                )
                .await?
                .into_typed::<u64>()?,
            17
        );
        let replayed: Option<String> = executor
            .invoke_and_await_agent_by_id(&component, &worker, Some(&key), METHOD, args)
            .await?
            .into_typed()?;
        assert_eq!(replayed, result);
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let replayed_history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        OplogShape::of(&replayed_history).assert_settled();
        for start in &recorded {
            let PublicOplogEntry::Start(params) = &start.entry else {
                unreachable!()
            };
            assert_eq!(
                replayed_history.starts_of(&params.function_name),
                history.starts_of(&params.function_name),
                "replay must not start {} again",
                params.function_name
            );
            let before = history.call(start.oplog_index);
            let after = replayed_history.call(start.oplog_index);
            assert_eq!(
                (after.ends, after.deliveries, after.discards),
                (before.ends, before.deliveries, before.discards),
                "replay must not add an End or a marker to {}",
                params.function_name
            );
        }
        assert_eq!(
            authority.check_cards_count(),
            checks_before_restart + recovery_checks,
            "replay of a completed import must not check cards beyond the recovery boundary"
        );
    }
    Ok(())
}
