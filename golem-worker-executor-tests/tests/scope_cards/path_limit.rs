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

//! The limit on the path segments of a filesystem grant in a card that an agent derives. The
//! limit is part of each derivation's recorded authorization decision, so a replay keeps the
//! recorded answer, and it applies only to the grants that the agent requests. A stored card with
//! a longer path keeps working.

use super::*;
use golem_common::model::InvocationId;
use golem_common::model::oplog::HostResponsePermissionCardDecision;
use golem_common::model::oplog::payload::types::SerializablePermissionError;
use test_r::{test, timeout};

const DERIVE_FILESYSTEM_READS: &str = "derive_filesystem_reads";

/// The owner of every filesystem grant in these tests: each agent of the test environment.
const OWNER: &str = "test@golem/test-app/test-env/*/*";

/// The derivations that `derive_filesystem_reads` makes, in order.
const DERIVATIONS: [HostFunctionName; 3] = [
    HostFunctionName::GolemPermissionsDeriveDecision,
    HostFunctionName::GolemPermissionsDeriveFromWalletDecision,
    HostFunctionName::GolemPermissionsDeriveScopeDecision,
];

const TOO_LONG: &str = "the path pattern has 257 segments; a permission card allows at most 256";

fn path_of(segments: usize) -> String {
    "/a".repeat(segments)
}

/// A grant on every file of the agents of the test environment.
fn filesystem_parent_grant() -> Vec<PolymorphicPermissionPattern> {
    parse_grants(&[format!("filesystem({OWNER}) @ * : * : /**").as_str()])
}

/// The answer that each derivation decision of the invocation `key` recorded, with the decision.
async fn recorded_derivation_answers(
    executor: &TestWorkerExecutor,
    owned: &OwnedAgentId,
    key: &InvocationId,
) -> anyhow::Result<
    Vec<(
        HostFunctionName,
        Result<Vec<u8>, SerializablePermissionError>,
    )>,
> {
    let owner = executor
        .active_agent(owned)
        .await
        .ok_or_else(|| anyhow::anyhow!("the agent is not active"))?;
    let entries = read_whole_oplog(&owner).await;
    let started = entries
        .iter()
        .find_map(|(index, entry)| {
            matches!(entry,
                OplogEntry::AgentInvocationStarted { invocation_id, .. } if invocation_id == key
            )
            .then_some(*index)
        })
        .ok_or_else(|| anyhow::anyhow!("the invocation was not started"))?;
    let oplog = owner.execution().oplog();
    let mut answers = Vec::new();
    for (_, entry) in entries
        .range(started.next()..)
        .take_while(|(_, entry)| !matches!(entry, OplogEntry::AgentInvocationFinished { .. }))
    {
        let OplogEntry::End {
            start_index,
            response: Some(response),
            ..
        } = entry
        else {
            continue;
        };
        let Some(OplogEntry::Start { function_name, .. }) = entries.get(start_index) else {
            continue;
        };
        if !DERIVATIONS.contains(function_name) {
            continue;
        }
        let HostResponse::PermissionCardDecision(HostResponsePermissionCardDecision { result }) =
            oplog
                .download_payload(response.clone())
                .await
                .map_err(anyhow::Error::msg)?
        else {
            anyhow::bail!("the decision at {start_index} recorded another response");
        };
        answers.push((function_name.clone(), result));
    }
    Ok(answers)
}

/// A derivation that asks for a path of 257 segments is refused by its authorization decision,
/// which records the refusal. After a restart the agent replays that invocation with the recorded
/// answers, and a later derivation of a path of 256 segments succeeds.
#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn derivations_refuse_a_path_longer_than_a_card_allows_in_their_recorded_decisions(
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
        .grant("ScopeCardAgent", filesystem_parent_grant())
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "path-limit-refused");
    let (_, worker) = start_card_agent(&executor, &authority, &component, &caller).await?;
    let owned = OwnedAgentId::new(context.default_environment_id, &worker.agent_id);

    let key = IdempotencyKey::fresh();
    let stored_key = executor
        .external_invocation_key(&worker.agent_id, &key, DERIVE_FILESYSTEM_READS)
        .await?;
    let refused = executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller,
            &key,
            DERIVE_FILESYSTEM_READS,
            data_value!(OWNER.to_string(), path_of(257)),
        )
        .await?
        .into_typed::<Vec<String>>()?;

    assert_eq!(refused.len(), 3);
    for outcome in &refused {
        assert!(
            outcome.starts_with("invalid-pattern: ") && outcome.contains(TOO_LONG),
            "each derivation must refuse the long path with the limit message: {outcome}"
        );
    }
    let answers = recorded_derivation_answers(&executor, &owned, &stored_key).await?;
    assert_eq!(
        answers,
        DERIVATIONS
            .iter()
            .map(|decision| (
                decision.clone(),
                Err(SerializablePermissionError::InvalidPattern(
                    TOO_LONG.to_string()
                ))
            ))
            .collect::<Vec<_>>(),
        "each decision must record the refusal, so that a replay returns it"
    );
    assert_eq!(authority.create_card_count(), 0, "no card was created");

    let executor = executor.restart(Teardown::Drop).await?;
    let accepted = executor
        .invoke_and_await_typed::<Vec<String>>(
            &component,
            &caller,
            DERIVE_FILESYSTEM_READS,
            data_value!(OWNER.to_string(), path_of(256)),
        )
        .await?;

    assert_eq!(accepted, ["ok", "ok", "ok"], "256 segments are allowed");
    assert_eq!(
        authority.create_card_count(),
        2,
        "the replay creates no card; the derivation and the wallet derivation each create one"
    );
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    OplogShape::of(&history).assert_settled();
    Ok(())
}

/// The limit applies to the grants that the agent requests. A child of a card with a block of
/// 300 segments inherits that block, and the derivation succeeds.
#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn a_derived_child_inherits_a_block_longer_than_a_new_card_allows(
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
    let long_block =
        parse_grants(&[format!("filesystem({OWNER}) @ * : * : {}", "/b".repeat(300)).as_str()]);
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .grant("ScopeCardAgent", scope_card_initial_permissions())
        .grant("ScopeCardAgent", filesystem_parent_grant())
        .update_agent_provision_config("ScopeCardAgent", |config| {
            config
                .initial_permissions
                .lower_bound
                .negative
                .extend(long_block);
        })
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "path-limit-inherited-block");
    start_card_agent(&executor, &authority, &component, &caller).await?;

    let outcomes = executor
        .invoke_and_await_typed::<Vec<String>>(
            &component,
            &caller,
            DERIVE_FILESYSTEM_READS,
            data_value!(OWNER.to_string(), "/a".to_string()),
        )
        .await?;

    assert_eq!(
        outcomes[0], "ok",
        "derive copies the parent's block into the child without counting its segments"
    );
    Ok(())
}

/// An agent without the permission to derive gets `not-permitted` first, as before the limit:
/// for a path that is too long, and for a path that does not parse, which the derivation reads
/// only after its decision. A wallet derivation parses its grants before its decision.
#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn a_derivation_without_permission_reports_not_permitted_before_the_path_limit(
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
        .grant("ScopeCardAgent", filesystem_parent_grant())
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "path-limit-not-permitted");
    start_card_agent(&executor, &authority, &component, &caller).await?;

    let too_long = executor
        .invoke_and_await_typed::<Vec<String>>(
            &component,
            &caller,
            DERIVE_FILESYSTEM_READS,
            data_value!(OWNER.to_string(), path_of(257)),
        )
        .await?;
    let unparsable = executor
        .invoke_and_await_typed::<Vec<String>>(
            &component,
            &caller,
            DERIVE_FILESYSTEM_READS,
            data_value!(OWNER.to_string(), "relative/path".to_string()),
        )
        .await?;

    for outcome in &too_long {
        assert!(
            outcome.starts_with("not-permitted: "),
            "the permission check comes before the path limit: {outcome}"
        );
    }
    let kinds = unparsable
        .iter()
        .map(|outcome| outcome.split(':').next().unwrap_or_default())
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        ["not-permitted", "invalid-pattern", "not-permitted"],
        "a grant that does not parse is left to the parse that comes after the decision"
    );
    Ok(())
}

/// A card that was stored before the limit can hold a grant with more segments than a new card
/// allows. The agent still reads the file that the grant names, and the grant covers no other
/// file.
#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn a_stored_card_with_a_longer_path_lets_the_agent_read_the_file_at_that_depth(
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
    let directory = path_of(299);
    let granted = format!("{directory}/granted.txt");
    let other = format!("{directory}/other.txt");
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .unique()
        .without_default_host_permissions("FileSystem")
        .add_ro_file("FileSystem", &granted, "initial-file-system/files/foo.txt")?
        .add_ro_file("FileSystem", &other, "initial-file-system/files/bar.txt")?
        .grant(
            "FileSystem",
            [
                filesystem_permission("read", &granted),
                filesystem_permission("stat", &granted),
            ],
        )
        .store()
        .await?;
    let agent = agent_key!("FileSystem", "path-limit-stored-card-read");
    start_card_agent(&executor, &authority, &component, &agent).await?;

    let read = executor
        .invoke_and_await_typed::<Result<String, String>>(
            &component,
            &agent,
            "read_file",
            data_value!(granted.clone()),
        )
        .await?;
    let refused = executor
        .invoke_and_await_typed::<Result<String, String>>(
            &component,
            &agent,
            "read_file",
            data_value!(other.clone()),
        )
        .await?;

    assert_eq!(
        read,
        Ok("foo\n".to_string()),
        "the grant of 300 segments names this file"
    );
    assert_guest_error(
        &refused,
        is_not_permitted,
        "the grant does not name the file next to the granted file",
    );
    Ok(())
}
