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

//! These tests damage an oplog entry in the storage so that it does not decode, and drive the
//! production call path that reads it. A read that does not decode fails for good. A guest read of
//! the oplog of another agent fails only the call that made the read: the reader records the error
//! as the result of that call and does not recover. The start of an agent that does not decode its
//! own oplog fails that agent: the oplog gets one `Recovery` error and no other outcome, and the
//! pending keyed invocation stays pending until a later start reads the oplog.

use crate::Tracing;

use futures::{StreamExt, TryStreamExt};

use anyhow::Context;
use golem_common::model::agent::AgentMode;
use golem_common::model::card::parse_polymorphic_permission;
use golem_common::model::oplog::{
    AgentError, OplogEntry, OplogErrorKind, OplogIndex, PublicOplogEntry, PublicOplogEntryWithIndex,
};
use golem_common::model::{AgentId, AgentStatus, IdempotencyKey, OwnedAgentId};
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::{SETTLE_TIMEOUT, TestDsl, within};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::golem_config::OplogConfig;
use golem_worker_executor::storage::indexed::sqlite::SqliteIndexedStorage;
use golem_worker_executor::storage::indexed::{IndexedStorageLabelledApi, IndexedStorageNamespace};
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides,
    WorkerExecutorTestDependencies, sqlite_storage_config, start_with_overrides,
};
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("agent_counters")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// The codec version byte of every stored oplog entry.
const ENTRY_VERSION: u8 = 3;
/// A codec version that no reader knows.
const UNKNOWN_VERSION: u8 = 255;
/// The oplog index of the entry that the tests make unreadable.
const UNREADABLE_ENTRY: u64 = 2;
/// How long a test waits for the calls that read the unreadable entry.
const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// The stored oplog rows of one agent, in the SQLite indexed storage of executors started with
/// the SQLite storage config.
pub(crate) struct StoredOplogRows {
    indexed: SqliteIndexedStorage,
    database: String,
    namespace: IndexedStorageNamespace,
    key: String,
}

impl StoredOplogRows {
    pub(crate) async fn open(
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
        owned_agent_id: &OwnedAgentId,
    ) -> anyhow::Result<Self> {
        let indexed_config = golem_worker_executor::derive_disjoint_sqlite_config(
            &sqlite_storage_config(deps, context),
            "indexed",
        );
        Ok(Self {
            indexed: SqliteIndexedStorage::configured(&indexed_config).await?,
            database: indexed_config.database.clone(),
            namespace: IndexedStorageNamespace::OpLog {
                owned_agent_id: owned_agent_id.clone(),
                agent_mode: AgentMode::Durable,
            },
            key: owned_agent_id.storage_key(),
        })
    }

    /// Every stored row, by oplog index, as the bytes the storage holds.
    pub(crate) async fn rows(&self) -> anyhow::Result<Vec<(u64, Vec<u8>)>> {
        Ok(self
            .indexed
            .with_entity("test", "read_rows", "entry")
            .read_raw(self.namespace.clone(), &self.key, 1, 1_000_000)
            .await?)
    }

    /// Replaces the stored bytes of the entry at `index`.
    pub(crate) async fn replace(&self, index: u64, bytes: &[u8]) -> anyhow::Result<()> {
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", self.database)).await?;
        let updated = sqlx::query(
            "UPDATE index_storage SET value = ? WHERE namespace = 'durable-worker-oplog' AND key = ? AND id = ?",
        )
        .bind(bytes)
        .bind(&self.key)
        .bind(index as i64)
        .execute(&pool)
        .await?
        .rows_affected();
        pool.close().await;
        anyhow::ensure!(updated == 1, "no stored oplog entry {index} to replace");
        Ok(())
    }

    /// Sets the codec version byte of the entry at `index` to one that no reader knows, and gives
    /// the original bytes back.
    pub(crate) async fn make_unreadable(&self, index: u64) -> anyhow::Result<Vec<u8>> {
        let (_, original) = self
            .rows()
            .await?
            .into_iter()
            .find(|(id, _)| *id == index)
            .ok_or_else(|| anyhow::anyhow!("no stored oplog entry {index}"))?;
        assert_eq!(original[0], ENTRY_VERSION);
        let mut corrupt = original.clone();
        corrupt[0] = UNKNOWN_VERSION;
        self.replace(index, &corrupt).await?;
        Ok(original)
    }
}

/// Decodes the stored rows after `after`. Every one of them must decode.
pub(crate) fn decoded_after(rows: &[(u64, Vec<u8>)], after: u64) -> Vec<(u64, OplogEntry)> {
    rows.iter()
        .filter(|(index, _)| *index > after)
        .map(|(index, bytes)| {
            let entry = golem_common::serialization::decode::<OplogEntry>(bytes)
                .unwrap_or_else(|error| panic!("stored oplog entry {index} must decode: {error}"));
            (*index, entry)
        })
        .collect()
}

/// Whether `entry` is the `Recovery` error that fails `agent_id` because its own oplog does not
/// read. The error text names the agent and holds each of `parts`.
pub(crate) fn is_own_read_failure(entry: &OplogEntry, agent_id: &AgentId, parts: &[&str]) -> bool {
    matches!(
        entry,
        OplogEntry::Error {
            kind: OplogErrorKind::Recovery,
            error: AgentError::InternalError(text),
            ..
        } if text.contains(&format!("The oplog of {agent_id} failed"))
            && parts.iter().all(|part| text.contains(part))
    )
}

/// An executor without archive layers, so every entry stays in the primary oplog, that retries a
/// failed recovery within half a second.
fn overrides() -> TestExecutorOverrides {
    let oplog = OplogConfig {
        indexed_storage_layers: 1,
        blob_storage_layers: 0,
        ..Default::default()
    };
    TestExecutorOverrides {
        configure: Some(Arc::new(move |runtime| {
            runtime.oplog = oplog.clone();
            runtime.suspend.suspend_after = Duration::from_secs(300);
            runtime.retry.min_delay = Duration::from_millis(50);
            runtime.retry.max_delay = Duration::from_millis(500);
        })),
        ..Default::default()
    }
}

/// The `Start` indexes of the calls of `function_name` in `oplog` after `after`, each with
/// whether the oplog holds a terminal (`End` or `Cancelled`) for it.
fn host_calls(
    oplog: &[PublicOplogEntryWithIndex],
    function_name: &str,
    after: OplogIndex,
) -> Vec<(OplogIndex, bool)> {
    oplog
        .starts_of(function_name)
        .into_iter()
        .filter(|start| start.oplog_index > after)
        .map(|start| {
            let terminated = oplog.call(start.oplog_index).terminal_count() > 0;
            (start.oplog_index, terminated)
        })
        .collect()
}

const GET_OPLOG_NEXT: &str = "golem::api::get-oplog::get-next";
const SEARCH_OPLOG_NEXT: &str = "golem::api::search-oplog::get-next";

/// The text of `value` as it shows inside the debug form of a guest error string.
fn as_debug_text(value: &str) -> String {
    let quoted = format!("{value:?}");
    quoted[1..quoted.len() - 1].to_string()
}

/// Agent A reads the oplog of agent B with `get-oplog` and `search-oplog`, and entry 2 of B has a
/// version byte that no reader knows. The read error is the error of the call that made the read:
/// the call returns an error that names B, the entry and the version byte, and A records it as it
/// records any failed call. A does not recover and does not read again: A loads its instance one
/// time, its oplog holds one `Start` of the call with its `End` and no error, and A answers a
/// further call. B's stored oplog stays as it is.
#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn a_guest_read_of_an_unreadable_foreign_oplog_is_the_error_of_the_call(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, overrides()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .try_update_agent_provision_config("GolemHostApi", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .push(parse_polymorphic_permission(
                    "oplog(?env/*/*) @ * : read : *",
                )?);
            Ok::<_, golem_common::model::card::CardParseError>(())
        })?
        .store()
        .await?;
    let target = agent_key!("GolemHostApi", "unreadable-read-target");
    let getter = agent_key!("GolemHostApi", "unreadable-read-getter");
    let searcher = agent_key!("GolemHostApi", "unreadable-read-searcher");
    let target_id = executor.start_agent(&component.id, target.clone()).await?;
    let getter_id = executor.start_agent(&component.id, getter.clone()).await?;
    let searcher_id = executor
        .start_agent(&component.id, searcher.clone())
        .await?;
    executor
        .invoke_and_await_agent(
            &component,
            &target,
            "get_self_metadata_result",
            data_value!(),
        )
        .await?;

    // The healthy reads pass, so the permissions and the path are in place.
    assert_eq!(
        executor
            .invoke_and_await_agent(
                &component,
                &getter,
                "read_oplog_result",
                data_value!(target_id.agent_id),
            )
            .await?
            .into_typed::<Result<(), String>>()?,
        Ok(())
    );
    assert!(
        executor
            .invoke_and_await_agent(
                &component,
                &searcher,
                "search_oplog_result",
                data_value!(target_id.agent_id, "get"),
            )
            .await?
            .into_typed::<Result<Option<Vec<u64>>, String>>()?
            .is_ok()
    );
    futures::try_join!(
        executor.wait_for_status(&getter_id, AgentStatus::Idle, SETTLE_TIMEOUT),
        executor.wait_for_status(&searcher_id, AgentStatus::Idle, SETTLE_TIMEOUT),
        executor.wait_for_status(&target_id, AgentStatus::Idle, SETTLE_TIMEOUT),
    )?;
    let getter_end = OplogIndex::from_u64(executor.get_oplog_last_index(&getter_id).await?);
    let searcher_end = OplogIndex::from_u64(executor.get_oplog_last_index(&searcher_id).await?);
    executor.release().await?;

    let target_rows = StoredOplogRows::open(deps, &context, &target_id).await?;
    target_rows.make_unreadable(UNREADABLE_ENTRY).await?;
    let corrupt_rows = target_rows.rows().await?;

    let executor = start_with_overrides(deps, &context, overrides()).await?;
    let assert_names_the_entry = |error: &str| {
        let target_text = as_debug_text(&format!("oplog of {} is unreadable", target_id.agent_id));
        assert!(
            error.contains(&target_text)
                && error.contains(&format!(
                    "oplog entry {UNREADABLE_ENTRY}: unknown serialization version: {UNKNOWN_VERSION}"
                )),
            "the call error must name {target_text}, entry {UNREADABLE_ENTRY} and version {UNKNOWN_VERSION}: {error}"
        );
    };
    // A reader that recovers and reads again never completes the invocation.
    let (got, searched) = within(READ_TIMEOUT, "the readers to complete their calls", async {
        futures::try_join!(
            executor.invoke_and_await_agent(
                &component,
                &getter,
                "read_oplog_result",
                data_value!(target_id.agent_id),
            ),
            executor.invoke_and_await_agent(
                &component,
                &searcher,
                "search_oplog_result",
                data_value!(target_id.agent_id, "get"),
            ),
        )
    })
    .await
    .with_context(|| {
        format!(
            "instance loads of the readers: {} and {}",
            executor.instance_load_count(&getter_id.agent_id),
            executor.instance_load_count(&searcher_id.agent_id)
        )
    })??;
    assert_names_the_entry(
        &got.into_typed::<Result<(), String>>()?
            .expect_err("a read of an unreadable oplog must fail the call"),
    );
    assert_names_the_entry(
        &searched
            .into_typed::<Result<Option<Vec<u64>>, String>>()?
            .expect_err("a search of an unreadable oplog must fail the call"),
    );

    // Each reader answers a further call.
    futures::stream::iter([&getter, &searcher])
        .map(Ok)
        .try_for_each(|reader| {
            let executor = &executor;
            let component = &component;
            async move {
                assert!(
                    executor
                        .invoke_and_await_agent(
                            component,
                            reader,
                            "get_self_metadata_result",
                            data_value!(),
                        )
                        .await?
                        .into_typed::<Result<String, String>>()?
                        .is_ok()
                );
                anyhow::Ok(())
            }
        })
        .await?;

    let readers = [
        (&getter_id, GET_OPLOG_NEXT, getter_end),
        (&searcher_id, SEARCH_OPLOG_NEXT, searcher_end),
    ];
    futures::stream::iter(readers)
        .map(Ok)
        .try_for_each(|(reader, function_name, end)| {
            let executor = &executor;
            async move {
                assert_eq!(
                    executor.instance_load_count(&reader.agent_id),
                    1,
                    "{reader} must not recover because of the failed read"
                );
                let oplog = executor.get_oplog(reader, OplogIndex::INITIAL).await?;
                let calls = host_calls(&oplog, function_name, end);
                assert_eq!(
                    calls.len(),
                    1,
                    "the failed read must be one call, not read again: {calls:?}"
                );
                assert!(calls[0].1, "the failed read call must end: {calls:?}");
                let failures = oplog
                    .iter()
                    .filter(|entry| entry.oplog_index > end)
                    .filter(|entry| {
                        matches!(
                            entry.entry,
                            PublicOplogEntry::Error(_) | PublicOplogEntry::AgentInvocationFailed(_)
                        )
                    })
                    .collect::<Vec<_>>();
                assert!(
                    failures.is_empty(),
                    "{reader} must record the failed read as a call result, not as a failure: {failures:?}"
                );
                anyhow::Ok(())
            }
        })
        .await?;
    assert_eq!(target_rows.rows().await?, corrupt_rows);
    Ok(())
}

/// A keyed invocation of an idle agent is pending when the start of the agent reads an entry that
/// does not decode, before the head of its oplog. The read fails for good, so the start fails the
/// agent. The waiter learns the read error. The oplog gets the pending invocation and one
/// `Recovery` error that names the agent, the entry and the version byte, and no cancellation or
/// invocation terminal. A later waiter for the same key learns the read error again. After the
/// entry reads again, the next start recovers the agent, and the pending invocation runs once.
#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn a_start_that_cannot_decode_its_oplog_fails_the_agent_and_leaves_a_keyed_invocation_pending(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, overrides()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent = agent_key!("Counter", "unreadable-start-pending-key");
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &agent, "increment", data_value!())
            .await?
            .into_typed::<u32>()?,
        1
    );
    executor
        .wait_for_status(&agent_id, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    executor.release().await?;

    let stored = StoredOplogRows::open(deps, &context, &agent_id).await?;
    let healthy_rows = stored.rows().await?;
    let head = healthy_rows.last().expect("the agent has an oplog").0;
    assert!(
        head > UNREADABLE_ENTRY,
        "the unreadable entry must be before the head"
    );
    let original = stored.make_unreadable(UNREADABLE_ENTRY).await?;
    let corrupt_rows = stored.rows().await?;

    let executor = start_with_overrides(deps, &context, overrides()).await?;
    let key = IdempotencyKey::fresh();
    let unreadable_entry = format!("entry {UNREADABLE_ENTRY}");
    let unknown_version = format!("unknown serialization version: {UNKNOWN_VERSION}");
    let assert_read_error = |result: anyhow::Result<_>| {
        let error = result.expect_err("an agent whose oplog does not read must not run");
        let message = format!("{error:#}");
        assert!(
            message.contains(&unknown_version)
                && message.contains(&unreadable_entry)
                && message.contains(&agent_id.agent_id.to_string()),
            "the waiter must learn the read error of the entry: {message}"
        );
    };
    assert_read_error(
        within(
            READ_TIMEOUT,
            "the waiter of the keyed invocation",
            executor.invoke_and_await_agent_with_key(
                &component,
                &agent,
                &key,
                "increment",
                data_value!(),
            ),
        )
        .await?,
    );
    assert!(!executor.worker_is_loaded(&agent_id).await);

    let after_failure = stored.rows().await?;
    assert_eq!(
        after_failure
            .iter()
            .filter(|(index, _)| *index <= head)
            .cloned()
            .collect::<Vec<_>>(),
        corrupt_rows,
        "the failed start must not change the stored history"
    );
    let added = decoded_after(&after_failure, head);
    assert!(
        matches!(
            added.as_slice(),
            [(_, OplogEntry::PendingAgentInvocation { .. }), (_, failure)]
                if is_own_read_failure(
                    failure,
                    &agent_id.agent_id,
                    &[unreadable_entry.as_str(), unknown_version.as_str()],
                )
        ),
        "the failed start must add the pending invocation and one Recovery error, and no other outcome: {added:?}"
    );

    // A second waiter for the same key finds no completed result: it learns the read error again.
    assert_read_error(
        within(
            READ_TIMEOUT,
            "the waiter of the keyed invocation",
            executor.invoke_and_await_agent_with_key(
                &component,
                &agent,
                &key,
                "increment",
                data_value!(),
            ),
        )
        .await?,
    );
    let after_lookup = stored.rows().await?;
    assert_eq!(after_lookup, after_failure);
    executor.release().await?;

    // The recorded failure stays until the next start. After the entry reads again, that start
    // recovers the agent, and the pending invocation runs once.
    stored.replace(UNREADABLE_ENTRY, &original).await?;
    let executor = start_with_overrides(deps, &context, overrides()).await?;
    assert_eq!(
        executor.get_worker_metadata(&agent_id).await?.status,
        AgentStatus::Failed
    );
    assert_eq!(
        executor
            .invoke_and_await_agent_with_key(&component, &agent, &key, "increment", data_value!())
            .await?
            .into_typed::<u32>()?,
        2,
        "the pending invocation runs once after its oplog reads again"
    );
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &agent, "increment", data_value!())
            .await?
            .into_typed::<u32>()?,
        3
    );
    let errors = decoded_after(&stored.rows().await?, head)
        .into_iter()
        .filter(|(_, entry)| matches!(entry, OplogEntry::Error { .. }))
        .collect::<Vec<_>>();
    assert!(
        matches!(
            errors.as_slice(),
            [(_, failure)]
                if is_own_read_failure(
                    failure,
                    &agent_id.agent_id,
                    &[unreadable_entry.as_str(), unknown_version.as_str()],
                )
        ),
        "the oplog must hold only the Recovery error of the failed start: {errors:?}"
    );
    Ok(())
}
