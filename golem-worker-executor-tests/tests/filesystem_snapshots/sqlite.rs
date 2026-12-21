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

//! SQLite databases in the agent filesystem across snapshots and tail replays.

use super::*;
use golem_worker_executor_test_utils::Teardown;
use pretty_assertions::assert_eq;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("initial_file_system")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("constructor_parameter_echo")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("snapshot_sqlite_effect")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// The state that `getState` of `SqliteSnapshotAgent` gives.
pub(super) async fn sqlite_state(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent: &ParsedAgentKey,
) -> anyhow::Result<serde_json::Value> {
    let state = executor
        .invoke_and_await_agent(component, agent, "getState", data_value!())
        .await?
        .into_typed::<String>()?;
    Ok(serde_json::from_str(&state)?)
}

/// `SqliteSnapshotAgent` holds an in-memory database, a file-backed database at an absolute path
/// and a file-backed database at a relative path. The snapshot holds the bytes of the in-memory
/// database and the locations of the file-backed ones. After a restart the filesystem snapshot
/// gives back the database files, the typed load opens them again at their locations, and the
/// agent has all its rows.
#[test]
#[timeout("4m")]
async fn ts_sqlite_snapshot_keeps_in_memory_databases_and_restores_file_databases_from_the_filesystem_snapshot(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("constructor_parameter_echo")] constructor_parameter_echo: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let component = executor
            .component_dep(&context.default_environment_id, constructor_parameter_echo)
            .store()
            .await?;
        let agent = agent_key!("SqliteSnapshotAgent", "sqlite-recovery");
        let worker_id = executor.start_agent(&component.id, agent.clone()).await?;

        executor
            .invoke_and_await_agent(&component, &agent, "addItem", data_value!("apple"))
            .await?;
        newest_snapshot_confirmed(&executor, &worker_id).await?;
        executor
            .invoke_and_await_agent(&component, &agent, "addItem", data_value!("banana"))
            .await?;
        executor
            .invoke_and_await_agent(&component, &agent, "addLog", data_value!("started"))
            .await?;
        newest_snapshot_confirmed(&executor, &worker_id).await?;
        executor
            .invoke_and_await_agent(&component, &agent, "setLabel", data_value!("after-init"))
            .await?;
        let before = sqlite_state(&executor, &component, &agent).await?;
        assert_eq!(
            before,
            serde_json::json!({
                "label": "after-init",
                "items": ["apple", "banana"],
                "logs": ["started"],
                "notes": ["started"],
            })
        );
        newest_snapshot_confirmed(&executor, &worker_id).await?;

        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let multipart = oplog
            .iter()
            .rev()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::Snapshot(SnapshotParams {
                    state: PublicSnapshotState::Application(application),
                    ..
                }) => Some(application.data.clone()),
                _ => None,
            })
            .ok_or_else(|| anyhow!("no snapshot record before the restart"))?;
        let PublicSnapshotData::Multipart(multipart) = multipart else {
            return Err(anyhow!("the snapshot is not multipart: {multipart:?}"));
        };
        let names: Vec<&str> = multipart.parts.iter().map(|part| &*part.name).collect();
        assert_eq!(names, vec!["state", "db:memDb"]);
        assert_eq!(multipart.parts[1].content_type, "application/x-sqlite3");
        let MultipartPartData::Raw(memory_database) = &multipart.parts[1].data else {
            return Err(anyhow!("the db:memDb part is not raw bytes"));
        };
        assert!(
            !memory_database.data.is_empty(),
            "the db:memDb part is empty"
        );
        let MultipartPartData::Json(envelope) = &multipart.parts[0].data else {
            return Err(anyhow!("the state part is not JSON"));
        };
        let file_databases = envelope
            .data
            .get("fileDatabases")
            .ok_or_else(|| anyhow!("the envelope has no fileDatabases: {:?}", envelope.data))?;
        assert_eq!(
            file_databases["fileDb"],
            serde_json::json!("/tmp/sqlite-snapshot-test.db")
        );
        let relative = file_databases["relativeDb"]
            .as_str()
            .ok_or_else(|| anyhow!("no location for relativeDb: {file_databases:?}"))?;
        assert!(
            relative.starts_with('/') && relative.ends_with("/sqlite-relative-test.db"),
            "the location of relativeDb is {relative}"
        );

        let executor = executor.restart(Teardown::Release).await?;
        let mut events = executor.capture_output(&worker_id).await?;

        let after = sqlite_state(&executor, &component, &agent).await?;
        assert_snapshot_recovery_loaded(&mut events).await;
        assert_eq!(after, before);

        executor
            .invoke_and_await_agent(&component, &agent, "addItem", data_value!("cherry"))
            .await?;
        executor
            .invoke_and_await_agent(&component, &agent, "addLog", data_value!("recovered"))
            .await?;
        assert_eq!(
            sqlite_state(&executor, &component, &agent).await?,
            serde_json::json!({
                "label": "after-init",
                "items": ["apple", "banana", "cherry"],
                "logs": ["started", "recovered"],
                "notes": ["started", "recovered"],
            })
        );
        executor.check_oplog_is_queryable(&worker_id).await?;
        assert_eq!(
            invocation_shape(&executor.stored_oplog(&worker_id.agent_id).await),
            InvocationShape::settled()
        );
        Ok(())
    })
    .await
}

/// `SqliteSnapshotAgent` takes a snapshot after every second invocation (the constructor counts
/// as one), so the `getState` below is recorded after the last snapshot and is replayed after the
/// restart. The typed load opens the file-backed databases again on the files that the filesystem
/// snapshot gave back, and the replayed `getState` must make the same filesystem host calls as
/// the live one did, so the snapshot recovery succeeds without a fall back to a full replay.
#[test]
#[timeout("4m")]
async fn ts_sqlite_tail_replay_after_a_filesystem_restore_matches_the_live_run(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("constructor_parameter_echo")] constructor_parameter_echo: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let component = executor
            .component_dep(&context.default_environment_id, constructor_parameter_echo)
            .store()
            .await?;
        let agent = agent_key!("SqliteSnapshotAgent", "sqlite-tail-replay");
        let worker_id = executor.start_agent(&component.id, agent.clone()).await?;

        executor
            .invoke_and_await_agent(&component, &agent, "addItem", data_value!("apple"))
            .await?;
        newest_snapshot_confirmed(&executor, &worker_id).await?;
        executor
            .invoke_and_await_agent(&component, &agent, "addLog", data_value!("started"))
            .await?;
        executor
            .invoke_and_await_agent(&component, &agent, "setLabel", data_value!("after-init"))
            .await?;
        newest_snapshot_confirmed(&executor, &worker_id).await?;
        let before = sqlite_state(&executor, &component, &agent).await?;

        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let last_snapshot = oplog
            .iter()
            .rposition(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
            .ok_or_else(|| anyhow!("no snapshot record before the restart"))?;
        assert!(
            oplog[last_snapshot..]
                .iter()
                .any(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_))),
            "no invocation is recorded after the last snapshot"
        );

        let executor = executor.restart(Teardown::Release).await?;
        let mut events = executor.capture_output(&worker_id).await?;

        let after = sqlite_state(&executor, &component, &agent).await?;
        assert_snapshot_recovery_loaded(&mut events).await;
        assert_eq!(after, before);

        executor
            .invoke_and_await_agent(&component, &agent, "addLog", data_value!("recovered"))
            .await?;
        assert_eq!(
            sqlite_state(&executor, &component, &agent).await?,
            serde_json::json!({
                "label": "after-init",
                "items": ["apple"],
                "logs": ["started", "recovered"],
                "notes": ["started", "recovered"],
            })
        );
        executor.check_oplog_is_queryable(&worker_id).await?;
        assert_eq!(
            invocation_shape(&executor.stored_oplog(&worker_id.agent_id).await),
            InvocationShape::settled()
        );
        Ok(())
    })
    .await
}

#[test]
#[timeout("6m")]
async fn effect_sqlite_snapshots_restore_files_and_replay_the_suffix_in_both_modes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("snapshot_sqlite_effect")] snapshot_sqlite_effect: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for agent_type in ["SimpleSqlite", "MultipartSqlite"] {
        let context = TestContext::new(last_unique_id);
        with_snapshot_store(|store| async move {
            let executor =
                start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
            let component = executor
                .component_dep(&context.default_environment_id, snapshot_sqlite_effect)
                .store()
                .await?;
            let agent = agent_key!(agent_type, "effect-sqlite");
            let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
            executor
                .invoke_and_await_agent(&component, &agent, "append", data_value!(17.0f64))
                .await?;
            newest_snapshot_confirmed(&executor, &worker_id).await?;

            let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            let snapshot = oplog
                .iter()
                .rev()
                .find_map(|entry| match &entry.entry {
                    PublicOplogEntry::Snapshot(SnapshotParams {
                        state: PublicSnapshotState::Application(application),
                        ..
                    }) => Some(&application.data),
                    _ => None,
                })
                .ok_or_else(|| anyhow!("no Effect snapshot"))?;
            let PublicSnapshotData::Multipart(snapshot) = snapshot else {
                return Err(anyhow!("Effect snapshot is not multipart"));
            };
            let names: Vec<_> = snapshot
                .parts
                .iter()
                .map(|part| part.name.as_str())
                .collect();
            assert_eq!(
                names,
                if agent_type == "SimpleSqlite" {
                    vec!["state", "db:memory", "db:temp"]
                } else {
                    vec!["state", "db:memory", "db:temp", "part:opaque"]
                }
            );
            let MultipartPartData::Json(envelope) = &snapshot.parts[0].data else {
                return Err(anyhow!("Effect state is not JSON"));
            };
            let locations = envelope.data["fileDatabases"]
                .as_object()
                .ok_or_else(|| anyhow!("no file database locations"))?;
            assert_eq!(locations.len(), 2);
            assert!(
                locations["file"]
                    .as_str()
                    .unwrap()
                    .ends_with("/effect-sqlite.db")
            );
            assert!(
                locations["wrappedFile"]
                    .as_str()
                    .unwrap()
                    .ends_with("/effect-sqlite-wrapped.db")
            );

            // This recorded read is a suffix after the confirmed snapshot. The load warms
            // SQLite before replay, so these reads retain the live host-call sequence.
            executor
                .invoke_and_await_agent(&component, &agent, "inspect", data_value!())
                .await?;
            let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            let last_snapshot = oplog
                .iter()
                .rposition(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
                .unwrap();
            assert!(
                oplog[last_snapshot..].iter().any(|entry| matches!(
                    entry.entry,
                    PublicOplogEntry::AgentInvocationStarted(_)
                ))
            );
            let executor = executor.restart(Teardown::Release).await?;
            let mut events = executor.capture_output(&worker_id).await?;
            let restored = executor
                .invoke_and_await_agent(&component, &agent, "inspect", data_value!())
                .await?
                .into_typed::<String>()?;
            assert_snapshot_recovery_loaded(&mut events).await;
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&restored)?,
                serde_json::json!({
                    "count": 1, "values": [[17], [17], [17], [17]]
                })
            );
            executor
                .invoke_and_await_agent(&component, &agent, "append", data_value!(31.0f64))
                .await?;

            let updated = executor
                .update_component(&component.id, "golem_it_snapshot_sqlite_effect")
                .await?;
            executor
                .manual_update_worker(&worker_id, updated.revision, false)
                .await?;
            executor
                .wait_for_component_revision(&worker_id, updated.revision, Duration::from_secs(60))
                .await?;
            executor
                .invoke_and_await_agent(&updated, &agent, "append", data_value!(53.0f64))
                .await?;
            let state = executor
                .invoke_and_await_agent(&updated, &agent, "inspect", data_value!())
                .await?
                .into_typed::<String>()?;
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&state)?,
                serde_json::json!({
                    "count": 3, "values": [[17, 31, 53], [17, 31, 53], [17, 31, 53], [17, 31, 53]]
                })
            );
            executor.check_oplog_is_queryable(&worker_id).await?;
            assert_eq!(
                invocation_shape(&executor.stored_oplog(&worker_id.agent_id).await),
                InvocationShape::settled()
            );
            executor.release().await?;
            Ok(())
        })
        .await?;
    }
    Ok(())
}
