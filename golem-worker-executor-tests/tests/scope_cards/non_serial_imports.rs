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
use golem_worker_executor_test_utils::{EmulatedWorkerService, WorkerServiceOptions};
use test_r::{test, timeout};

const SELF_WALLET: &str = "golem::permissions::wallet::self-wallet";
const SELF_VERSION: &str = "golem::permissions::wallet::self-version";
const INSPECT_DECISION: &str = "golem::permissions::inspect::inspect-card-decision";
const DERIVE_DECISION: &str = "golem::permissions::derive::derive-decision";
const DERIVE_FROM_WALLET_DECISION: &str = "golem::permissions::derive::derive-from-wallet-decision";
const DERIVE_SCOPE_DECISION: &str = "golem::permissions::derive::derive-scope-decision";
const DERIVE_PERSIST: &str = "golem::permissions::derive::persist-derived-card";
const REVOKE_PERSIST: &str = "golem::permissions::revoke::persist-revoked-cards";
const INSTALL_DECISION: &str = "golem::permissions::wallet::install-card-decision";
const INSTALL_TRANSFER: &str = "golem::permissions::wallet::install-card-transfer";
const WALL_CLOCK_NOW: &str = "wall_clock::now";
const INVOKE_AND_AWAIT: &str = "golem::rpc::wasm-rpc::invoke_and_await";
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

permission_import_test!(derive_import_live, "live", "derive");
permission_import_test!(derive_import_pending_restart, "pending-restart", "derive");
permission_import_test!(
    derive_import_completed_restart,
    "completed-restart",
    "derive"
);
permission_import_test!(derive_import_dropped, "dropped", "derive");
permission_import_test!(derive_import_lost_end, "lost-end", "derive");
permission_import_test!(
    derive_decision_pending_restart,
    "pending-restart",
    "derive-decision"
);
permission_import_test!(derive_decision_lost_end, "lost-end", "derive-decision");

permission_import_test!(derive_from_wallet_import_live, "live", "derive-from-wallet");
permission_import_test!(
    derive_from_wallet_import_pending_restart,
    "pending-restart",
    "derive-from-wallet"
);
permission_import_test!(
    derive_from_wallet_import_completed_restart,
    "completed-restart",
    "derive-from-wallet"
);
permission_import_test!(
    derive_from_wallet_import_dropped,
    "dropped",
    "derive-from-wallet"
);
permission_import_test!(
    derive_from_wallet_import_lost_end,
    "lost-end",
    "derive-from-wallet"
);

permission_import_test!(derive_scope_import_live, "live", "derive-scope");
permission_import_test!(
    derive_scope_import_pending_restart,
    "pending-restart",
    "derive-scope"
);
permission_import_test!(
    derive_scope_import_completed_restart,
    "completed-restart",
    "derive-scope"
);
permission_import_test!(derive_scope_import_dropped, "dropped", "derive-scope");
permission_import_test!(derive_scope_import_lost_end, "lost-end", "derive-scope");

permission_import_test!(revoke_import_live, "live", "revoke");
permission_import_test!(revoke_import_pending_restart, "pending-restart", "revoke");
permission_import_test!(
    revoke_import_completed_restart,
    "completed-restart",
    "revoke"
);
permission_import_test!(revoke_import_dropped, "dropped", "revoke");
permission_import_test!(revoke_import_lost_end, "lost-end", "revoke");

permission_import_test!(install_import_live, "live", "install");
permission_import_test!(install_import_pending_restart, "pending-restart", "install");
permission_import_test!(
    install_import_completed_restart,
    "completed-restart",
    "install"
);
permission_import_test!(install_import_dropped, "dropped", "install");
permission_import_test!(install_import_lost_end, "lost-end", "install");
permission_import_test!(
    install_decision_pending_restart,
    "pending-restart",
    "install-decision"
);
permission_import_test!(install_decision_lost_end, "lost-end", "install-decision");

permission_import_test!(install_wallet_card_import_live, "live", "install-wallet");
permission_import_test!(
    install_wallet_card_import_lost_end,
    "lost-end",
    "install-wallet"
);

permission_import_test!(scope_card_lend_allowed_live, "live", "lend");
permission_import_test!(
    scope_card_lend_allowed_pending_restart,
    "pending-restart",
    "lend"
);
permission_import_test!(
    scope_card_lend_allowed_completed_restart,
    "completed-restart",
    "lend"
);
permission_import_test!(scope_card_lend_allowed_dropped, "dropped", "lend");
permission_import_test!(scope_card_lend_allowed_lost_end, "lost-end", "lend");

permission_import_test!(scope_card_lend_denied_live, "live", "lend-denied");
permission_import_test!(
    scope_card_lend_denied_pending_restart,
    "pending-restart",
    "lend-denied"
);
permission_import_test!(
    scope_card_lend_denied_completed_restart,
    "completed-restart",
    "lend-denied"
);
permission_import_test!(scope_card_lend_denied_dropped, "dropped", "lend-denied");
permission_import_test!(scope_card_lend_denied_lost_end, "lost-end", "lend-denied");

/// Asserts that the single `invoke-and-await` call lends a scope card, and that its `Start`
/// records the lend's outcome: a denial for a refused lend, none for an allowed one.
#[track_caller]
fn assert_lend_start(history: &[PublicOplogEntryWithIndex], denied: bool) {
    let starts = history.starts_of(INVOKE_AND_AWAIT);
    assert_eq!(starts.len(), 1, "{}", history.describe());
    let PublicOplogEntry::Start(start) = &starts[0].entry else {
        unreachable!()
    };
    assert_eq!(
        start.denial.is_some(),
        denied,
        "the lend's outcome recorded in its Start ({:?}):\n{}",
        start.denial,
        history.describe()
    );
}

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
    // An install delivers the card to its target through the worker service. The executor keeps
    // the service alive across restarts: it holds the overrides it started with.
    let worker_service = if matches!(import, "install" | "install-decision" | "install-wallet") {
        Some(EmulatedWorkerService::start(WorkerServiceOptions::default()).await?)
    } else {
        None
    };
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start_with(deps, TestContext::new(last_unique_id), |overrides| {
        let overrides = overrides.with_agent_sockets();
        match &worker_service {
            Some(worker_service) => overrides.with_worker_service(worker_service),
            None => overrides,
        }
    })
    .await?;
    let card_verbs: &[&str] = match import {
        "inspect-allowed" | "inspect-allowed-decision" => &["inspect"],
        "derive" | "derive-decision" | "derive-from-wallet" | "derive-scope" => &["derive"],
        "revoke" => &["derive", "revoke"],
        "install" | "install-decision" => &["derive", "install"],
        "install-wallet" => &["install"],
        "lend" => &["derive"],
        "lend-denied" => &["derive", "revoke"],
        _ => &[],
    };
    let component = executor
        .component_dep(&context.default_environment_id, guest)
        .unique();
    let component = if card_verbs.is_empty() {
        component
    } else {
        component.grant(
            "SharedTally",
            card_verbs.iter().map(|verb| {
                parse_polymorphic_permission(&format!("card(*) @ * : {verb} : *"))
                    .expect("valid card grant")
            }),
        )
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
    if matches!(import, "install-wallet" | "lend-denied") {
        // A concrete card in the wallet, which the install transfers to the agent itself: the
        // transfer start checks that the card the decision saw in the wallet is still there.
        // `lend-denied` derives a scope card from it and revokes it before the lend.
        let card = StoredCard::Concrete(Card {
            card_id: CardId::new(),
            parent_ids: Vec::new(),
            lower_positive: vec![
                parse_permission_fields("config", "*/*/*/*/*", "*", "read", "*")
                    .expect("valid card grant"),
            ],
            lower_negative: Vec::new(),
            upper_positive: Vec::new(),
            upper_negative: Vec::new(),
            created_at: jiff::Timestamp::now(),
            expires_at: None,
            system_card: false,
            managed_by: None,
        });
        authority.add_card(card.clone());
        executor.queue_card_install(&worker.agent_id, card).await?;
    }

    let dropping = scenario == "dropped";
    let losing_end = scenario == "lost-end";
    let restarting = scenario == "pending-restart" || losing_end;
    let replaying = scenario == "completed-restart" || dropping;
    // The replay-to-live boundary of a recovery may check the agent's cards. A restart before
    // the import measures that cost, so the restart after it can show that replay of the
    // completed import adds no check of its own.
    let (executor, recovery_checks) = if replaying {
        if import == "lend-denied" {
            // The queued wallet card arrives at the next card-event boundary, which checks it at
            // the card service. It must arrive before the measured restart, so that the
            // measurement holds only the recovery's own checks.
            executor
                .invoke_and_await_agent_by_id(
                    &component,
                    &worker,
                    None,
                    "read_total",
                    data_value!(),
                )
                .await?;
        }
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
        "derive-decision" => "derive",
        "install-decision" => "install",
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
        "derive" | "derive-from-wallet" => (
            HostFunctionName::GolemPermissionsDerivePersist,
            DERIVE_PERSIST,
        ),
        "derive-decision" => (
            HostFunctionName::GolemPermissionsDeriveDecision,
            DERIVE_DECISION,
        ),
        "derive-scope" => (
            HostFunctionName::GolemPermissionsCardLiveness,
            CARD_LIVENESS_FUNCTION,
        ),
        "revoke" => (
            HostFunctionName::GolemPermissionsRevokePersist,
            REVOKE_PERSIST,
        ),
        "install" | "install-wallet" => (
            HostFunctionName::GolemPermissionsInstallTransfer,
            INSTALL_TRANSFER,
        ),
        "install-decision" => (
            HostFunctionName::GolemPermissionsInstallDecision,
            INSTALL_DECISION,
        ),
        "lend" | "lend-denied" => (
            HostFunctionName::GolemRpcWasmRpcInvokeAndAwaitResult,
            INVOKE_AND_AWAIT,
        ),
        _ => unreachable!(),
    };
    let expected = match import {
        "card-id" => "id".to_string(),
        "inspect-allowed" | "inspect-allowed-decision" => format!("granted {initial_grants}"),
        "inspect-denied" => "not-permitted".to_string(),
        "self-wallet" => "template".to_string(),
        "self-version" => String::new(),
        "derive" | "derive-decision" | "derive-from-wallet" => "derived concrete".to_string(),
        "derive-scope" => "scope".to_string(),
        "revoke" => "revoked 1".to_string(),
        "install" | "install-decision" | "install-wallet" => "installed".to_string(),
        "lend" => "lent".to_string(),
        "lend-denied" => "denied".to_string(),
        _ => unreachable!(),
    };
    let cards_created_before = authority.create_card_count();
    let cards_stored_before = authority.stored_card_count();
    let cards_revoked_before = authority.revoke_card_count();

    let (entered, release) =
        executor.gate_next_oplog_function_end(&worker.agent_id, held, losing_end);
    let mut release = Some(release);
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
    if matches!(import, "derive" | "derive-decision" | "derive-scope") {
        assert_calls(&admitted, SELF_WALLET, 1, Some(false));
    }
    if import == "derive" {
        assert_calls(&admitted, DERIVE_DECISION, 1, None);
        assert_calls(&admitted, CARD_LIVENESS_FUNCTION, 1, None);
    }
    if import == "derive-scope" {
        assert_calls(&admitted, DERIVE_SCOPE_DECISION, 1, None);
    }
    if matches!(import, "revoke" | "install" | "install-decision") {
        assert_calls(&admitted, DERIVE_FROM_WALLET_DECISION, 1, None);
        assert_calls(&admitted, DERIVE_PERSIST, 1, Some(false));
    }
    if matches!(import, "install" | "install-decision") {
        assert_calls(&admitted, CARD_LIVENESS_FUNCTION, 1, None);
    }
    if import == "install" {
        assert_calls(&admitted, INSTALL_DECISION, 1, None);
    }
    if import == "install-wallet" {
        assert_calls(&admitted, SELF_WALLET, 1, Some(false));
        assert_calls(&admitted, CARD_LIVENESS_FUNCTION, 1, None);
        assert_calls(&admitted, INSTALL_DECISION, 1, None);
    }
    if matches!(import, "lend" | "lend-denied") {
        // The lend is decided when the call starts: its `Start` holds the outcome before the
        // call's `End` exists.
        assert_lend_start(&admitted, import == "lend-denied");
        assert_calls(&admitted, DERIVE_SCOPE_DECISION, 1, None);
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
        if matches!(import, "lend" | "lend-denied") {
            // `invoke-and-await` runs in the import's own subtask, not in a retained task. The
            // guest dropped it while its `End` append was in flight, so the invocation settles
            // only after that append: release it first.
            if let Some(release) = release.take() {
                let _ = release.send(());
            }
        }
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
    if let Some(release) = release.take() {
        let _ = release.send(());
    }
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
        (Some(result), "revoke") if losing_end => {
            // The repair of a revoke whose End was lost finds the card already revoked.
            assert!(result.starts_with("CardRevoked("), "{result}");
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
    if matches!(import, "install" | "install-decision" | "install-wallet") {
        // The transfer delivers the card to this agent as a queued card event. The next card
        // event boundary of the agent, at the start of an invocation, records its arrival.
        executor
            .invoke_and_await_agent_by_id(&component, &worker, None, "read_total", data_value!())
            .await?;
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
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
        "derive" | "derive-decision" => {
            recorded.extend(assert_calls(&history, SELF_WALLET, 1, Some(false)));
            recorded.extend(assert_calls(&history, DERIVE_DECISION, 1, None));
            recorded.extend(assert_calls(&history, CARD_LIVENESS_FUNCTION, 1, None));
            recorded.extend(assert_calls(&history, DERIVE_PERSIST, 1, terminal));
            assert_in_order(
                &history,
                &[DERIVE_DECISION, CARD_LIVENESS_FUNCTION, DERIVE_PERSIST],
            );
        }
        "derive-from-wallet" => {
            recorded.extend(assert_calls(&history, DERIVE_FROM_WALLET_DECISION, 1, None));
            recorded.extend(assert_calls(&history, DERIVE_PERSIST, 1, terminal));
            assert_in_order(&history, &[DERIVE_FROM_WALLET_DECISION, DERIVE_PERSIST]);
        }
        "derive-scope" => {
            recorded.extend(assert_calls(&history, SELF_WALLET, 1, Some(false)));
            recorded.extend(assert_calls(&history, DERIVE_SCOPE_DECISION, 1, None));
            recorded.extend(assert_calls(&history, CARD_LIVENESS_FUNCTION, 1, terminal));
            assert_calls(&history, DERIVE_PERSIST, 0, None);
            assert_in_order(&history, &[DERIVE_SCOPE_DECISION, CARD_LIVENESS_FUNCTION]);
        }
        "revoke" => {
            recorded.extend(assert_calls(&history, DERIVE_FROM_WALLET_DECISION, 1, None));
            recorded.extend(assert_calls(&history, DERIVE_PERSIST, 1, Some(false)));
            recorded.extend(assert_calls(&history, REVOKE_PERSIST, 1, terminal));
            assert_in_order(&history, &[DERIVE_PERSIST, REVOKE_PERSIST]);
            assert_eq!(
                count_entries(&history, |entry| matches!(
                    entry,
                    PublicOplogEntry::CardRevokedCascade(params)
                        if !params.revoked_card_ids.is_empty()
                )),
                // The repair of a revoke whose `End` was lost finds the card already revoked
                // at the card service and applies its local revocation again.
                1 + usize::from(losing_end),
                "the revoke applies its cascade once per attempt:\n{}",
                history.describe()
            );
        }
        "install" | "install-decision" => {
            recorded.extend(assert_calls(&history, DERIVE_FROM_WALLET_DECISION, 1, None));
            recorded.extend(assert_calls(&history, DERIVE_PERSIST, 1, Some(false)));
            recorded.extend(assert_calls(&history, CARD_LIVENESS_FUNCTION, 1, None));
            recorded.extend(assert_calls(&history, INSTALL_DECISION, 1, None));
            recorded.extend(assert_calls(&history, INSTALL_TRANSFER, 1, terminal));
            assert_in_order(
                &history,
                &[
                    DERIVE_PERSIST,
                    CARD_LIVENESS_FUNCTION,
                    INSTALL_DECISION,
                    INSTALL_TRANSFER,
                ],
            );
            assert_eq!(
                (
                    count_entries(&history, |entry| matches!(
                        entry,
                        PublicOplogEntry::CardTransferStarted(_)
                    )),
                    count_entries(&history, |entry| matches!(
                        entry,
                        PublicOplogEntry::CardTransferred(_)
                    )),
                ),
                (1, 1),
                "the install transfers the card once:\n{}",
                history.describe()
            );
        }
        "install-wallet" => {
            recorded.extend(assert_calls(&history, SELF_WALLET, 1, Some(false)));
            recorded.extend(assert_calls(&history, CARD_LIVENESS_FUNCTION, 1, None));
            recorded.extend(assert_calls(&history, INSTALL_DECISION, 1, None));
            recorded.extend(assert_calls(&history, INSTALL_TRANSFER, 1, terminal));
            assert_calls(&history, DERIVE_PERSIST, 0, None);
            assert_in_order(
                &history,
                &[
                    SELF_WALLET,
                    CARD_LIVENESS_FUNCTION,
                    INSTALL_DECISION,
                    INSTALL_TRANSFER,
                ],
            );
            assert_eq!(
                (
                    count_entries(&history, |entry| matches!(
                        entry,
                        PublicOplogEntry::CardTransferStarted(_)
                    )),
                    count_entries(&history, |entry| matches!(
                        entry,
                        PublicOplogEntry::CardTransferred(_)
                    )),
                ),
                (1, 1),
                "the install transfers the wallet card once:\n{}",
                history.describe()
            );
        }
        "lend" | "lend-denied" => {
            let denied = import == "lend-denied";
            recorded.extend(assert_calls(&history, SELF_WALLET, 1, Some(false)));
            recorded.extend(assert_calls(&history, DERIVE_SCOPE_DECISION, 1, None));
            recorded.extend(assert_calls(
                &history,
                CARD_LIVENESS_FUNCTION,
                1,
                Some(false),
            ));
            if denied {
                recorded.extend(assert_calls(&history, REVOKE_PERSIST, 1, Some(false)));
            }
            recorded.extend(assert_calls(&history, INVOKE_AND_AWAIT, 1, terminal));
            assert_lend_start(&history, denied);
            assert_in_order(&history, &[DERIVE_SCOPE_DECISION, INVOKE_AND_AWAIT]);
        }
        _ => unreachable!(),
    }
    let (derivations, revocations) = match import {
        "derive" | "derive-decision" | "derive-from-wallet" | "install" | "install-decision" => {
            (1, 0)
        }
        "revoke" => (1, 1),
        "lend-denied" => (0, 1),
        _ => (0, 0),
    };
    assert_eq!(
        authority.stored_card_count() - cards_stored_before,
        derivations,
        "every derivation persists exactly one card, also when its End is lost"
    );
    // A derivation reads the wall clock once in a recorded call of the import's invocation, and
    // records its card's `CardDerived` audit once, also when the repair of a lost `End` derives.
    let clock_reads = history
        .starts_of(WALL_CLOCK_NOW)
        .into_iter()
        .filter(|start| {
            matches!(&start.entry, PublicOplogEntry::Start(params)
                if params.invocation_id.map(|id| id.anchor) == Some(method_start))
        })
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        clock_reads.len(),
        derivations,
        "{WALL_CLOCK_NOW} calls of the import:\n{}",
        history.describe()
    );
    for read in &clock_reads {
        let call = history.call(read.oplog_index);
        assert_eq!(
            (call.ends.len(), call.deliveries.len(), call.discards.len()),
            (1, 0, 0),
            "{WALL_CLOCK_NOW} settles without a marker:\n{}",
            history.describe()
        );
    }
    recorded.extend(clock_reads);
    assert_eq!(
        count_entries(&history, |entry| matches!(
            entry,
            PublicOplogEntry::CardDerived(_)
        )),
        derivations,
        "every derivation records exactly one CardDerived audit:\n{}",
        history.describe()
    );
    if !losing_end {
        assert_eq!(
            (
                authority.create_card_count() - cards_created_before,
                authority.revoke_card_count() - cards_revoked_before,
            ),
            (derivations, revocations),
            "the card service sees each write once"
        );
    }

    if replaying {
        let checks_before_restart = authority.check_cards_count();
        let writes_before_restart = (
            authority.create_card_count(),
            authority.revoke_card_count(),
            authority.stored_card_count(),
        );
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
        assert_eq!(
            (
                authority.create_card_count(),
                authority.revoke_card_count(),
                authority.stored_card_count(),
            ),
            writes_before_restart,
            "replay of a completed import must not write to the card service"
        );
    }
    Ok(())
}

/// A sibling invocation's card-event boundary revokes the root of a `derive-scope` call while the
/// `End` of the call's liveness check is held. The scope card was derived for a scope that lost
/// its root before the delivery, so its handle reaches the guest retired: it is refused as a
/// `derive-scope` parent and for RPC lending, live and when replay reproduces the call after a
/// restart.
#[test]
#[timeout("180s")]
async fn derive_scope_root_revoked_before_delivery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, guest)
        .unique()
        .grant(
            "SharedTally",
            [parse_polymorphic_permission("card(*) @ * : derive : *").expect("valid card grant")],
        )
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;
    let card = StoredCard::Concrete(Card {
        card_id: CardId::new(),
        parent_ids: Vec::new(),
        lower_positive: vec![
            parse_permission_fields("config", "*/*/*/*/*", "*", "read", "*")
                .expect("valid card grant"),
        ],
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: jiff::Timestamp::now(),
        expires_at: None,
        system_card: false,
        managed_by: None,
    });
    let root = card.card_id();
    authority.add_card(card.clone());
    executor.queue_card_install(&worker.agent_id, card).await?;

    let (entered, release) = executor.gate_next_oplog_function_end(
        &worker.agent_id,
        HostFunctionName::GolemPermissionsCardLiveness,
        false,
    );
    let mut output = executor.make_worker_log_event_stream(&worker).await?;
    let key = IdempotencyKey::fresh();
    let args = data_value!(
        Option::<PromiseId>::None,
        "derive-scope-revoked".to_string()
    );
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
        "the derive-scope liveness check reaches its End",
        entered,
    )
    .await??;
    output
        .wait_for_stdout("permission import sibling task progressed\n", GATE_TIMEOUT)
        .await?;

    // The revocation is applied at the card-event boundary of a sibling invocation, before the
    // derive-scope result is delivered.
    executor
        .queue_card_revocation(&worker.agent_id, root)
        .await?;
    assert_eq!(
        within(
            GATE_TIMEOUT,
            "a sibling invocation applies the revocation while the End is held",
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
    executor.commit_oplog(&worker.agent_id).await?;
    let revoked = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert!(
        revoked.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::CardRevokedCascade(params)
                if params.revoked_card_ids.contains(&root))),
        "the sibling boundary must apply the revocation:\n{}",
        revoked.describe()
    );
    let liveness = revoked.starts_of(CARD_LIVENESS_FUNCTION);
    assert_eq!(liveness.len(), 1, "{}", revoked.describe());
    assert!(
        revoked.call(liveness[0].oplog_index).deliveries.is_empty(),
        "the derive-scope result is not delivered yet:\n{}",
        revoked.describe()
    );

    let _ = release.send(());
    let result: Option<String> = within(
        GATE_TIMEOUT,
        "the derive-scope result",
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
    assert_eq!(
        result.as_deref(),
        Some("not-permitted denied"),
        "the retired scope handle must be refused as a parent and for lending"
    );
    executor
        .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    OplogShape::of(&history).assert_settled();
    let decisions = history.starts_of(DERIVE_SCOPE_DECISION);
    assert_eq!(decisions.len(), 2, "{}", history.describe());
    // The handle reached the guest retired, so the lend is refused because the invocation does
    // not hold the handle, before the revoked root of its card is considered.
    assert_lend_start(&history, true);
    let PublicOplogEntry::Start(lend) = &history.starts_of(INVOKE_AND_AWAIT)[0].entry else {
        unreachable!()
    };
    assert!(
        lend.denial
            .as_deref()
            .is_some_and(|denial| denial.contains("handle is not valid in this invocation")),
        "the lend of the retired handle records its refusal ({:?}):\n{}",
        lend.denial,
        history.describe()
    );

    let executor = executor.restart(Teardown::Drop).await?;
    assert_eq!(
        executor
            .invoke_and_await_agent_by_id(&component, &worker, None, "read_total", data_value!())
            .await?
            .into_typed::<u64>()?,
        17,
        "replay of the derive-scope call and of its refused uses must not diverge"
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
    assert_eq!(
        replayed_history.starts_of(DERIVE_SCOPE_DECISION),
        decisions,
        "replay must not decide again"
    );
    Ok(())
}

/// Where [`lend_after_root_revocation`] holds the `derive-scope-revoked` call while a sibling
/// invocation's card-event boundary revokes the wallet root of the lent scope card.
enum LendHold {
    /// The `End` of the `upsert` call that binds the lending target. The scope handle was
    /// delivered held, and replay retires it before the lend.
    UpsertEnd,
    /// The `End` of the `get-by-id` call right before the lend. Replay retires the handle only
    /// at the lend's own `Start`.
    GetByIdEnd,
    /// The lend itself, after it was decided and before its `Start` is appended.
    LendBeforeStart,
}

/// What [`lend_after_root_revocation`] observed live: the call's result and the `Start` of its
/// lend.
struct LendOutcome {
    result: String,
    lend_start: PublicOplogEntryWithIndex,
}

/// Runs `derive-scope-revoked`: the call derives a scope card from a wallet card, lends it in an
/// `invoke-and-await` call and then uses it as a `derive-scope` parent. A sibling invocation's
/// card-event boundary revokes the wallet card at the hold point. Returns the live result and
/// the `invoke-and-await` `Start`, after it checked that a restart replays the call to the same
/// result without a new `Start`, a new decision or a stall.
async fn lend_after_root_revocation(
    hold: LendHold,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    guest: &PrecompiledComponent,
) -> anyhow::Result<LendOutcome> {
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, guest)
        .unique()
        .grant(
            "SharedTally",
            [parse_polymorphic_permission("card(*) @ * : derive : *").expect("valid card grant")],
        )
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;
    let card = StoredCard::Concrete(Card {
        card_id: CardId::new(),
        parent_ids: Vec::new(),
        lower_positive: vec![
            parse_permission_fields("config", "*/*/*/*/*", "*", "read", "*")
                .expect("valid card grant"),
        ],
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: jiff::Timestamp::now(),
        expires_at: None,
        system_card: false,
        managed_by: None,
    });
    let root = card.card_id();
    authority.add_card(card.clone());
    executor.queue_card_install(&worker.agent_id, card).await?;

    let (end_gate, mut start_gate) = match hold {
        LendHold::UpsertEnd => (
            Some(executor.gate_next_oplog_function_end(
                &worker.agent_id,
                HostFunctionName::GolemRpcWasmRpcUpsert,
                false,
            )),
            None,
        ),
        LendHold::GetByIdEnd => (
            Some(executor.gate_next_oplog_function_end(
                &worker.agent_id,
                HostFunctionName::GolemRpcWasmRpcGetById,
                false,
            )),
            None,
        ),
        LendHold::LendBeforeStart => (
            None,
            Some(executor.gate_next_replay_access_admission(
                &worker.agent_id,
                "invoke_and_await",
                golem_worker_executor_test_utils::ReplayAdmissionStage::BeforeLiveStart,
            )),
        ),
    };
    let mut output = executor.make_worker_log_event_stream(&worker).await?;
    let key = IdempotencyKey::fresh();
    let args = data_value!(
        Option::<PromiseId>::None,
        "derive-scope-revoked".to_string()
    );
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
    let release = match (end_gate, &mut start_gate) {
        (Some((entered, release)), _) => {
            within(GATE_TIMEOUT, "the held call reaches its End", entered).await??;
            Some(release)
        }
        (None, Some(gate)) => {
            within(
                GATE_TIMEOUT,
                "the lend is decided and waits before its Start",
                gate.entered(),
            )
            .await?;
            None
        }
        (None, None) => unreachable!(),
    };
    output
        .wait_for_stdout("permission import sibling task progressed\n", GATE_TIMEOUT)
        .await?;
    executor
        .queue_card_revocation(&worker.agent_id, root)
        .await?;
    assert_eq!(
        within(
            GATE_TIMEOUT,
            "a sibling invocation applies the revocation while the call is held",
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
    executor.commit_oplog(&worker.agent_id).await?;
    let revoked = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert!(
        revoked.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::CardRevokedCascade(params)
                if params.revoked_card_ids.contains(&root))),
        "the sibling boundary must apply the revocation:\n{}",
        revoked.describe()
    );
    assert!(
        revoked.starts_of(INVOKE_AND_AWAIT).is_empty(),
        "the lend has no Start yet:\n{}",
        revoked.describe()
    );
    match (release, start_gate) {
        (Some(release), _) => {
            let _ = release.send(());
        }
        (None, Some(gate)) => gate.release(),
        (None, None) => unreachable!(),
    }
    let result: Option<String> = within(
        GATE_TIMEOUT,
        "the derive-scope-revoked result",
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
    let result = result.expect("the call is not dropped");
    executor
        .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    OplogShape::of(&history).assert_settled();
    let lend = assert_calls(&history, INVOKE_AND_AWAIT, 1, Some(false));
    let decisions = history.starts_of(DERIVE_SCOPE_DECISION);
    assert_eq!(decisions.len(), 2, "{}", history.describe());

    let executor = executor.restart(Teardown::Drop).await?;
    assert_eq!(
        within(
            GATE_TIMEOUT,
            "the agent recovers",
            executor.invoke_and_await_agent_by_id(
                &component,
                &worker,
                None,
                "read_total",
                data_value!()
            ),
        )
        .await??
        .into_typed::<u64>()?,
        17,
        "replay of the lend and of its recorded outcome must not diverge"
    );
    let replayed: Option<String> = within(
        GATE_TIMEOUT,
        "the replayed result",
        executor.invoke_and_await_agent_by_id(&component, &worker, Some(&key), METHOD, args),
    )
    .await??
    .into_typed()?;
    assert_eq!(replayed.as_deref(), Some(result.as_str()));
    executor
        .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    let replayed_history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    OplogShape::of(&replayed_history).assert_settled();
    assert_eq!(
        replayed_history.starts_of(INVOKE_AND_AWAIT),
        history.starts_of(INVOKE_AND_AWAIT),
        "replay must not start the lend again"
    );
    assert_eq!(
        replayed_history.starts_of(DERIVE_SCOPE_DECISION),
        decisions,
        "replay must not decide again"
    );
    let before = history.call(lend[0].oplog_index);
    let after = replayed_history.call(lend[0].oplog_index);
    assert_eq!(
        (after.ends, after.deliveries, after.discards),
        (before.ends, before.deliveries, before.discards),
        "replay must not add an End or a marker to the lend"
    );
    Ok(LendOutcome {
        result,
        lend_start: lend[0].clone(),
    })
}

/// A sibling invocation's boundary revokes the wallet root of a scope card after the card's
/// handle was delivered held. The lend that follows is decided at its own synchronized boundary:
/// it is refused, and its `Start` records the refusal as its denial, so replay returns the
/// recorded denial instead of deciding from the replayed handle.
#[test]
#[timeout("180s")]
async fn scope_card_lend_after_a_sibling_revoked_its_root_is_recorded_denied(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let LendOutcome { result, lend_start } =
        lend_after_root_revocation(LendHold::UpsertEnd, last_unique_id, deps, guest).await?;
    assert_eq!(result, "not-permitted denied");
    let PublicOplogEntry::Start(start) = &lend_start.entry else {
        unreachable!()
    };
    assert_eq!(
        start.denial.as_deref(),
        Some("a root card of the scope card was revoked")
    );
    Ok(())
}

/// The revocation lands right before the lend. Replay retires the scope handle only at the
/// lend's own `Start`, so the replayed handle would still allow the lend when the call reads it;
/// the recorded denial is what replay returns.
#[test]
#[timeout("180s")]
async fn scope_card_lend_denial_replays_while_the_replayed_handle_is_held(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let LendOutcome { result, lend_start } =
        lend_after_root_revocation(LendHold::GetByIdEnd, last_unique_id, deps, guest).await?;
    assert_eq!(result, "not-permitted denied");
    let PublicOplogEntry::Start(start) = &lend_start.entry else {
        unreachable!()
    };
    assert_eq!(
        start.denial.as_deref(),
        Some("a root card of the scope card was revoked")
    );
    Ok(())
}

/// The lend is decided while its scope card's root is live, and the root is revoked before the
/// lend's `Start`. The `Start` records the allowed lend with its scope card. Replay retires the
/// scope handle before it reaches the lend, and still replays the recorded allowed lend.
#[test]
#[timeout("180s")]
async fn scope_card_lend_allowed_replays_while_the_replayed_handle_is_retired(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let LendOutcome { result, lend_start } =
        lend_after_root_revocation(LendHold::LendBeforeStart, last_unique_id, deps, guest).await?;
    // The handle is retired once the revocation is applied, so the later `derive-scope` refuses
    // it as a parent; what the callee answers is the recorded result of the allowed lend.
    assert!(result.starts_with("not-permitted "), "{result}");
    let PublicOplogEntry::Start(start) = &lend_start.entry else {
        unreachable!()
    };
    assert_eq!(
        start.denial, None,
        "the lend was allowed when it was decided"
    );
    Ok(())
}

fn count_entries(
    history: &[PublicOplogEntryWithIndex],
    predicate: impl Fn(&PublicOplogEntry) -> bool,
) -> usize {
    history
        .iter()
        .filter(|entry| predicate(&entry.entry))
        .count()
}

/// Asserts that the single call of each function ends before the call of the next one starts.
#[track_caller]
fn assert_in_order(history: &[PublicOplogEntryWithIndex], functions: &[&str]) {
    for pair in functions.windows(2) {
        let earlier = history.starts_of(pair[0])[0].oplog_index;
        let later = history.starts_of(pair[1])[0].oplog_index;
        assert!(
            history.call(earlier).ends[0].oplog_index < later,
            "{} ends before {} starts:\n{}",
            pair[0],
            pair[1],
            history.describe()
        );
    }
}
