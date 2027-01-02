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

//! Generated histories: a restart from a snapshot gives the tree and the results of a full replay.

use super::*;
use proptest::prelude::*;
use proptest::strategy::{Strategy, ValueTree};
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

/// One step of a generated history of an agent.
#[derive(Clone, Copy, Debug)]
enum Step {
    Operation(Operation),
    /// A manual update to a new revision with the declaration set of this index.
    ManualUpdate(usize),
}

/// The declaration sets of the generated histories.
fn declaration_set(index: usize) -> Vec<IFSEntry> {
    match index {
        0 => vec![],
        1 => vec![entry("foo.txt", "/ro1.txt", AgentFilePermissions::ReadOnly)],
        2 => vec![
            entry("foo.txt", "/ro1.txt", AgentFilePermissions::ReadOnly),
            entry("bar.txt", "/d/ro2.txt", AgentFilePermissions::ReadOnly),
        ],
        _ => vec![entry("baz.txt", "/rw.txt", AgentFilePermissions::ReadWrite)],
    }
}

fn step_strategy() -> impl proptest::strategy::Strategy<Value = Step> {
    let path = prop::sample::select(vec![
        "x.txt",
        "d",
        "d/y.txt",
        "ro1.txt",
        "rw.txt",
        "d/ro2.txt",
    ]);
    let other = prop::sample::select(vec!["x.txt", "z.txt", "d/y.txt", "e"]);
    prop_oneof![
        4 => path
            .clone()
            .prop_map(|path| Step::Operation(Operation::Write { path, content: "v" })),
        2 => path
            .clone()
            .prop_map(|path| Step::Operation(Operation::Remove { path })),
        1 => Just(Step::Operation(Operation::Mkdir { path: "d" })),
        2 => (path.clone(), other.clone())
            .prop_map(|(from, to)| Step::Operation(Operation::Rename { from, to })),
        2 => (path, other)
            .prop_map(|(existing, link)| Step::Operation(Operation::Link { existing, link })),
        1 => (0usize..4).prop_map(Step::ManualUpdate),
    ]
}

/// The tree of an agent and the number of operations that it applied.
type Outcome = (Box<[Box<str>]>, u32);

impl Agent {
    /// The tree of the agent and the number of operations that it applied.
    async fn outcome(&self, executor: &TestWorkerExecutor) -> anyhow::Result<Outcome> {
        Ok((
            self.describe(executor)
                .await?
                .into_iter()
                .map(String::into_boxed_str)
                .collect(),
            self.applied(executor).await?,
        ))
    }

    /// Runs `steps` in order. Gives the agent with the component of its last update, and the
    /// result of each step: the result of an operation, or the outcome of an update.
    async fn run_steps(
        self,
        executor: &TestWorkerExecutor,
        steps: &[Step],
    ) -> anyhow::Result<(Agent, Vec<String>)> {
        futures::stream::iter(steps)
            .map(Ok::<_, anyhow::Error>)
            .try_fold(
                (self, Vec::new()),
                |(agent, mut results), step| async move {
                    match step {
                        Step::Operation(operation) => {
                            results.push(agent.apply(executor, *operation).await?);
                            Ok((agent, results))
                        }
                        Step::ManualUpdate(set) => {
                            let updated =
                                agent.manual_update(executor, declaration_set(*set)).await?;
                            let outcome = agent
                                .update_results(executor)
                                .await?
                                .pop()
                                .ok_or_else(|| anyhow!("the update has no outcome"))?;
                            results.push(outcome);
                            Ok((
                                Agent {
                                    component: updated,
                                    ..agent
                                },
                                results,
                            ))
                        }
                    }
                },
            )
            .await
    }
}

/// How an agent of a generated history restarts.
#[derive(Clone, Copy, Debug)]
enum Restart {
    /// From its last usable periodic snapshot.
    FromSnapshot,
    /// With a full replay: before the restart, each periodic record of the agent is rejected,
    /// as a start that could not load it does, and the agent loses its periodic snapshots. The
    /// executor restarts on an empty root without periodic snapshots. A record without a
    /// filesystem snapshot name is usable without the store, so only the rejection keeps the
    /// start from selecting it. The agent stops before the rejection. The executor writes the
    /// snapshot record of an invocation after the caller gets the result, and a stopped agent
    /// writes no more records. So the rejection covers each automatic snapshot record that a
    /// start can select.
    FullReplay,
}

/// What the restart of a run of a generated history used.
#[derive(Debug)]
struct RestartSelection {
    /// The names of the restores of the restart that gave a tree.
    restored: Box<[Box<str>]>,
    /// The number of reads of automatic snapshot entries up to the end of the first call after
    /// the restart. A start reads the entry that it selected, to load its guest snapshot.
    automatic_reads: usize,
}

/// What a run of a generated history on one agent gives.
#[derive(Debug, PartialEq, Eq)]
struct HistoryRun {
    /// The result of each step, before the restart and then after it.
    results: Box<[Box<str>]>,
    /// The tree and the operation count right after the restart.
    restarted: Outcome,
    /// The tree and the operation count after the steps that follow the restart.
    finished: Outcome,
}

/// Runs `before` on an agent with snapshots, restarts it as `restart` says, and runs `after`
/// live. Gives the run and what the restart used.
async fn run_history(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    component: &PrecompiledComponent,
    initial: usize,
    (before, after): (&[Step], &[Step]),
    restart: Restart,
) -> anyhow::Result<(HistoryRun, RestartSelection)> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let agent = Agent::start(
            &executor,
            &context,
            component,
            "history",
            &declaration_set(initial),
        )
        .await?;
        let (agent, mut results) = agent.run_steps(&executor, before).await?;
        if let Restart::FullReplay = restart {
            agent.stop(&executor, &context).await?;
            let periodic_records = executor
                .get_oplog(&agent.worker_id, OplogIndex::INITIAL)
                .await?
                .into_iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
                .map(|entry| entry.oplog_index)
                .collect::<Vec<_>>();
            executor
                .reject_automatic_snapshots(&agent.worker_id.agent_id, periodic_records)
                .await?;
        }
        let (owned, fingerprint) = agent.incarnation(&executor, &context).await?;
        executor.release().await?;
        let root = tempfile::tempdir()?;
        if let Restart::FullReplay = restart {
            futures::stream::iter(store.snapshot_names(&owned, fingerprint).await)
                .filter(|name| std::future::ready(name.starts_with("p-")))
                .for_each(|name| {
                    let (store, owned) = (&store, &owned);
                    async move { store.lose(owned, fingerprint, &name).await }
                })
                .await;
        }
        let restores = store.completed_restore_names().len();
        let restarted = match restart {
            Restart::FromSnapshot => {
                start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?
            }
            Restart::FullReplay => {
                start_replaying_with(deps, &context, root.path(), Some(&store)).await?
            }
        };
        let restarted_outcome = agent.outcome(&restarted).await?;
        let selection = RestartSelection {
            restored: store.completed_restore_names()[restores..]
                .iter()
                .map(|name| name.as_str().into())
                .collect(),
            automatic_reads: restarted
                .oplog_service_call_count(&agent.worker_id.agent_id, "read_automatic_snapshot"),
        };
        let (agent, after_results) = agent.run_steps(&restarted, after).await?;
        results.extend(after_results);
        let finished = agent.outcome(&restarted).await?;
        restarted.release().await?;
        Ok((
            HistoryRun {
                results: results.into_iter().map(String::into_boxed_str).collect(),
                restarted: restarted_outcome,
                finished,
            },
            selection,
        ))
    })
    .await
}

#[test]
#[timeout("15m")]
async fn generated_histories_restart_from_a_snapshot_with_the_tree_and_the_results_of_a_full_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut runner = proptest::test_runner::TestRunner::deterministic();
    let histories = (
        0usize..3,
        proptest::collection::vec(step_strategy(), 1..12),
        0usize..12,
    );
    let cases = std::iter::repeat_with(|| {
        histories
            .new_tree(&mut runner)
            .map(|tree| tree.current())
            .map_err(|error| anyhow!("{error}"))
    })
    .take(10)
    .collect::<anyhow::Result<Vec<_>>>()?;

    let outcomes = futures::stream::iter(cases)
        .then(|(initial, steps, restart_at)| async move {
            let (before, after) = steps.split_at(restart_at.min(steps.len()));
            let run = |restart| {
                run_history(
                    deps,
                    last_unique_id,
                    initial_file_system,
                    initial,
                    (before, after),
                    restart,
                )
            };
            let (from_snapshot, snapshot_selection) = run(Restart::FromSnapshot).await?;
            let (full_replay, replay_selection) = run(Restart::FullReplay).await?;
            Ok::<_, anyhow::Error>((
                (from_snapshot != full_replay).then(|| {
                    format!(
                        "{initial} {before:?} | {after:?}: from a snapshot {from_snapshot:#?}, \
                         with a full replay {full_replay:#?}"
                    )
                }),
                snapshot_selection,
                (format!("{initial} {before:?}"), replay_selection),
            ))
        })
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<anyhow::Result<Vec<_>>>()?;
    let failures = outcomes
        .iter()
        .filter_map(|(failure, _, _)| failure.clone())
        .collect::<Vec<_>>();
    let snapshot_restores = outcomes
        .iter()
        .map(|(_, selection, _)| selection.restored.len())
        .sum::<usize>();
    let replays_from_a_periodic_record = outcomes
        .iter()
        .filter(|(_, _, (_, selection))| {
            selection.automatic_reads > 0
                || selection.restored.iter().any(|name| name.starts_with("p-"))
        })
        .map(|(_, _, (case, selection))| format!("{case}: {selection:?}"))
        .collect::<Vec<_>>();

    assert!(failures.is_empty(), "{failures:#?}");
    assert!(snapshot_restores > 0, "no restart restored a snapshot");
    assert!(
        replays_from_a_periodic_record.is_empty(),
        "a full-replay restart used a periodic record: {replays_from_a_periodic_record:#?}"
    );
    Ok(())
}

/// One step of a generated history with automatic updates.
#[derive(Clone, Copy, Debug)]
enum AutomaticStep {
    Operation(Operation),
    /// An automatic update to a new revision with the declaration set of `set`. With
    /// `reject_last`, a snapshot-assisted run rejects the last snapshot record first, so the
    /// update selects the record before it and replays the history after that record.
    AutomaticUpdate {
        set: usize,
        reject_last: bool,
    },
}

fn automatic_step_strategy() -> impl proptest::strategy::Strategy<Value = AutomaticStep> {
    prop_oneof![
        3 => step_strategy().prop_filter_map("an operation", |step| match step {
            Step::Operation(operation) => Some(AutomaticStep::Operation(operation)),
            Step::ManualUpdate(_) => None,
        }),
        1 => (0usize..4, any::<bool>())
            .prop_map(|(set, reject_last)| AutomaticStep::AutomaticUpdate { set, reject_last }),
    ]
}

/// How the automatic updates of a run of a generated history choose their strategy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UpdateStrategy {
    /// From a snapshot record, as the start selects it.
    Assisted,
    /// A full replay: each snapshot record is rejected before each update.
    FullReplay,
}

/// What a run of a generated history with automatic updates gives.
#[derive(Debug)]
struct AutomaticHistoryRun {
    /// The result of each operation, the outcome of each update without its details, and the
    /// tree right after a restart that follows each update.
    results: Box<[Box<str>]>,
    finished: Outcome,
    /// Whether an update restored a snapshot record and replayed a history after it.
    assisted_with_tail: bool,
    /// Whether an update restored a snapshot record.
    assisted: bool,
}

/// The outcome of the last update of `agent`, without its details.
async fn last_update_outcome(
    agent: &Agent,
    executor: &TestWorkerExecutor,
) -> anyhow::Result<String> {
    agent
        .update_results(executor)
        .await?
        .pop()
        .map(|outcome| {
            outcome
                .split_once(':')
                .map_or(outcome.clone(), |(kind, _)| kind.to_string())
        })
        .ok_or_else(|| anyhow!("the update has no outcome"))
}

/// The invocation returns before it writes its snapshot. Rejecting records any earlier can
/// leave the update free to select that snapshot, even in a full-replay run.
async fn snapshots_before_update(
    agent: &Agent,
    executor: &TestWorkerExecutor,
) -> anyhow::Result<Vec<OplogIndex>> {
    poll_some(
        SNAPSHOT_TIMEOUT,
        "a usable snapshot after the last invocation",
        || async {
            let oplog = executor
                .get_oplog(&agent.worker_id, OplogIndex::INITIAL)
                .await?;
            let newest = oplog
                .iter()
                .rev()
                .take_while(|entry| {
                    !matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
                })
                .find_map(|entry| match &entry.entry {
                    PublicOplogEntry::Snapshot(snapshot) => Some(snapshot),
                    _ => None,
                });
            let Some(snapshot) = newest else {
                return Ok(None);
            };
            if let Some(name) = &snapshot.filesystem_snapshot
                && !oplog.iter().any(|entry| {
                    matches!(
                        &entry.entry,
                        PublicOplogEntry::SnapshotConfirmed(confirmed)
                            if &confirmed.filesystem_snapshot == name
                    )
                })
            {
                return Ok(None);
            }
            Ok(Some(
                oplog
                    .into_iter()
                    .filter(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
                    .map(|entry| entry.oplog_index)
                    .collect(),
            ))
        },
    )
    .await
}

/// Runs `steps` on a new agent with snapshots after each invocation, with the updates of
/// `strategy`.
async fn run_automatic_history(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    component: &PrecompiledComponent,
    initial: usize,
    steps: &[AutomaticStep],
    strategy: UpdateStrategy,
) -> anyhow::Result<AutomaticHistoryRun> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let agent = Agent::start(
            &executor,
            &context,
            component,
            "automatic-history",
            &declaration_set(initial),
        )
        .await?;
        let (agent, results, assisted_with_tail, assisted) = futures::stream::iter(steps)
            .map(Ok::<_, anyhow::Error>)
            .try_fold(
                (agent, Vec::new(), false, false),
                |(agent, mut results, with_tail, assisted), step| {
                    let (executor, context) = (&executor, &context);
                    async move {
                        match step {
                            AutomaticStep::Operation(operation) => {
                                results.push(agent.apply(executor, *operation).await?);
                                Ok((agent, results, with_tail, assisted))
                            }
                            AutomaticStep::AutomaticUpdate { set, reject_last } => {
                                let records = snapshots_before_update(&agent, executor).await?;
                                let rejected = match (strategy, reject_last) {
                                    (UpdateStrategy::FullReplay, _) => records.clone(),
                                    (UpdateStrategy::Assisted, true) => {
                                        records.last().copied().into_iter().collect()
                                    }
                                    (UpdateStrategy::Assisted, false) => Vec::new(),
                                };
                                executor
                                    .reject_automatic_snapshots(&agent.worker_id.agent_id, rejected)
                                    .await?;
                                let target = executor
                                    .update_component_with_files(
                                        &agent.component.id,
                                        AGENT_TYPE,
                                        "it_initial_file_system_release",
                                        declaration_set(*set),
                                    )
                                    .await?;
                                agent.automatic_update_to(executor, &target).await?;
                                let outcome = last_update_outcome(&agent, executor).await?;
                                let selection = agent.assisted_selection(executor).await?;
                                let updated = outcome.starts_with("updated");
                                let agent = if updated { agent.on(&target) } else { agent };
                                // The selection is the one of the last successful update; it
                                // counts only when this update succeeded.
                                let selected = selection.filter(|_| updated);
                                let tail = selected.as_ref().is_some_and(|(index, _)| {
                                    records.last().is_some_and(|last| index < last)
                                });
                                results.push(outcome);
                                let (_, tree) =
                                    agent.restart_and_describe(executor, context).await?;
                                results.push(tree.join("\n"));
                                Ok((
                                    agent,
                                    results,
                                    with_tail || tail,
                                    assisted || selected.is_some(),
                                ))
                            }
                        }
                    }
                },
            )
            .await?;
        let finished = agent.outcome(&executor).await?;
        executor.release().await?;
        Ok(AutomaticHistoryRun {
            results: results.into_iter().map(String::into_boxed_str).collect(),
            finished,
            assisted_with_tail,
            assisted,
        })
    })
    .await
}

#[test]
#[timeout("20m")]
async fn generated_histories_with_automatic_updates_give_the_tree_and_the_results_of_a_full_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut runner = proptest::test_runner::TestRunner::deterministic();
    let histories = (
        0usize..3,
        proptest::collection::vec(automatic_step_strategy(), 2..10),
    );
    let cases = std::iter::repeat_with(|| {
        histories
            .new_tree(&mut runner)
            .map(|tree| tree.current())
            .map_err(|error| anyhow!("{error}"))
    })
    .take(16)
    .collect::<anyhow::Result<Vec<_>>>()?;

    let outcomes = futures::stream::iter(cases)
        .then(|(initial, steps)| async move {
            let run = |strategy| {
                run_automatic_history(
                    deps,
                    last_unique_id,
                    initial_file_system,
                    initial,
                    &steps,
                    strategy,
                )
            };
            let assisted = run(UpdateStrategy::Assisted).await?;
            let full_replay = run(UpdateStrategy::FullReplay).await?;
            let differs = assisted.results != full_replay.results
                || assisted.finished != full_replay.finished;
            Ok::<_, anyhow::Error>((
                differs.then(|| {
                    format!(
                        "{initial} {steps:?}: assisted {assisted:#?}, full replay {full_replay:#?}"
                    )
                }),
                assisted.assisted_with_tail,
                full_replay.assisted.then(|| format!("{initial} {steps:?}")),
            ))
        })
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<anyhow::Result<Vec<_>>>()?;
    let failures = outcomes
        .iter()
        .filter_map(|(failure, _, _)| failure.clone())
        .collect::<Vec<_>>();
    let assisted_full_replays = outcomes
        .iter()
        .filter_map(|(_, _, assisted)| assisted.clone())
        .collect::<Vec<_>>();

    assert!(failures.is_empty(), "{failures:#?}");
    assert!(
        outcomes.iter().any(|(_, with_tail, _)| *with_tail),
        "no case ran a snapshot-assisted update with a history after its record"
    );
    assert!(
        assisted_full_replays.is_empty(),
        "a full-replay run restored a snapshot record: {assisted_full_replays:#?}"
    );
    Ok(())
}
