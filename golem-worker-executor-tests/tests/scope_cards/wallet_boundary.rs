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

//! The card-event boundary around a `self-wallet` read: the handle of a lent scope card that the
//! read lists, and a card event that reaches the agent while the read holds the boundary.

use super::*;
use test_r::{test, timeout};

const SELF_WALLET: &str = "golem::permissions::wallet::self-wallet";

/// The read lists the lent scope card, and the test holds the read's `End`. A sibling invocation
/// of the `serial = false` target then crosses a card-event boundary that applies the revocation
/// of the card's root, which ends the lent scope before the guest receives the read's result. The
/// guest gets a retired handle, which `derive-scope` refuses as a parent. A handle held at the
/// delivery would be accepted.
#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn lent_scope_handle_is_created_retired_when_its_scope_ends_before_delivery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .grant("ScopeCardAgent", scope_card_initial_permissions())
        .grant("SharedScopeAgent", scope_card_initial_permissions())
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "retired-lent-caller");
    let target_name = "retired-lent-target";
    let target = agent_key!("SharedScopeAgent", target_name);
    let root_card_id = configure_scope_card_root(&authority, &component, &caller)?;
    let target_card = initial_card(&component, &target.agent_type.0)?;
    authority.add_card(target_card);
    executor.start_agent(&component.id, caller.clone()).await?;
    let target_worker = executor.start_agent(&component.id, target.clone()).await?;

    let (entered, release) = executor.gate_next_oplog_function_end(
        &target_worker.agent_id,
        HostFunctionName::GolemPermissionsSelfWallet,
        false,
    );
    let key = IdempotencyKey::fresh();
    let params = data_value!(target_name);
    executor
        .invoke_agent_with_key(
            &component,
            &caller,
            &key,
            "lend_scope_to_shared_observer",
            params.clone(),
        )
        .await?;
    within(
        GATE_TIMEOUT,
        "the wallet read of the lent scope card reaches its End",
        entered,
    )
    .await??;

    revoke_and_queue(&executor, &authority, &target_worker, root_card_id).await?;
    within(
        GATE_TIMEOUT,
        "a sibling invocation crosses a boundary while the read's End is held",
        executor.invoke_and_await_agent(&component, &target, "create_release", data_value!()),
    )
    .await??;
    let _ = release.send(());

    let (listed, parent_refused) = executor
        .invoke_and_await_typed_with_key::<(bool, bool)>(
            &component,
            &caller,
            &key,
            "lend_scope_to_shared_observer",
            params,
        )
        .await?;
    assert!(
        listed,
        "the read listed the lent scope card before its scope ended"
    );
    assert!(
        parent_refused,
        "a handle created after its scope ended must be retired"
    );

    let history = executor
        .get_oplog(&target_worker, OplogIndex::INITIAL)
        .await?;
    let reads = history.starts_of(SELF_WALLET);
    assert_eq!(reads.len(), 1, "{}", history.describe());
    let read = history.call(reads[0].oplog_index);
    assert_eq!(
        (read.ends.len(), read.deliveries.len(), read.discards.len()),
        (1, 1, 0),
        "{}",
        history.describe()
    );
    let cascade = cascade_index(&history, root_card_id)
        .expect("the sibling's boundary applies the revocation of the root");
    assert!(
        read.ends[0].oplog_index < cascade && cascade < read.deliveries[0].oplog_index,
        "the scope ends between the read's End and its delivery:\n{}",
        history.describe()
    );
    Ok(())
}

/// The test pauses the card check that a `self-wallet` read makes while it holds the agent's
/// card-event boundary, and delivers a card transfer to the agent meanwhile. The transfer waits
/// for the boundary, so the read lists the wallet without the received card and the next read
/// lists it. A read that released the boundary before its card check would let the transfer
/// commit inside the read.
#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn card_transfer_received_during_a_wallet_read_applies_after_the_read(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .grant("ScopeCardAgent", scope_card_initial_permissions())
        .store()
        .await?;
    let agent = agent_key!("ScopeCardAgent", "transfer-during-read");
    let (root_card_id, worker) =
        start_card_agent(&executor, &authority, &component, &agent).await?;
    let before = executor
        .invoke_and_await_typed::<u32>(&component, &agent, "wallet_card_count", data_value!())
        .await?;

    let mut gate = authority.gate_check_cards(vec![root_card_id]);
    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(&component, &agent, &key, "wallet_card_count", data_value!())
        .await?;
    within(GATE_TIMEOUT, "the wallet read's card check", gate.entered()).await??;

    let received = concrete_card(Vec::new(), "inspect", None);
    authority.add_card(received.clone());
    let transfer = executor.receive_card_transfer(
        &worker.agent_id,
        uuid::Uuid::new_v4(),
        received.card_id(),
        received.clone(),
    );
    tokio::pin!(transfer);
    assert!(
        tokio::time::timeout(Duration::from_millis(500), &mut transfer)
            .await
            .is_err(),
        "the transfer must wait for the boundary that the read holds"
    );
    gate.release();
    within(GATE_TIMEOUT, "the transfer after the read", transfer).await??;

    let during = executor
        .invoke_and_await_typed_with_key::<u32>(
            &component,
            &agent,
            &key,
            "wallet_card_count",
            data_value!(),
        )
        .await?;
    assert_eq!(
        during, before,
        "the read lists the wallet without the transfer that waited for it"
    );
    let after = executor
        .invoke_and_await_typed::<u32>(&component, &agent, "wallet_card_count", data_value!())
        .await?;
    assert_eq!(after, before + 1, "the next read lists the received card");
    Ok(())
}
