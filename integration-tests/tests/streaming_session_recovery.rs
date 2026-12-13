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

test_r::enable!();

#[test_r::sequential]
mod tests {
    use anyhow::{Context, ensure};
    use golem_api_grpc::proto::golem::worker::ResumeOperation;
    use golem_client::model::ComponentDto;
    use golem_common::model::agent::{OwnedAgentId, ParsedAgentKey};
    use golem_common::model::oplog::{
        OplogIndex, PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryWithIndex,
    };
    use golem_common::model::{InvocationId, PromiseId};
    use golem_common::schema::SchemaValue;
    use golem_common::{agent_key, data_value};
    use golem_schema::proto::golem::schema::schema_value;
    use golem_service_support::tracing::{
        TracingConfig, init_tracing_with_default_debug_env_filter,
    };
    use golem_test_framework::config::dsl_impl::TestUserContext;
    use golem_test_framework::config::{
        DbType, EnvBasedTestDependencies, EnvBasedTestDependenciesConfig, TestDependencies,
    };
    use golem_test_framework::dsl::{TestDsl, TestDslExtended};
    use integration_tests::agents::lookup_keyed_agent;
    use integration_tests::benchmarks::streaming_recovery::Topology;
    use integration_tests::cluster::{kill_executors, restart_executors};
    use integration_tests::invocation_session::{ReattachingSession, SessionCheckpoint, StreamId};
    use std::sync::Once;
    use std::time::Duration;
    use test_r::{test, timeout};

    const PHASE: Duration = Duration::from_secs(120);
    /// One default reconciliation interval plus slack, before any new guest demand.
    const RECONCILIATION_WAIT: Duration = Duration::from_secs(35);
    /// The record count of each completed session in an agent's earlier session history.
    const HISTORY_LENGTH: u32 = 1;
    /// The first record of each completed session in an agent's earlier session history.
    const HISTORY_DOMAIN: u32 = 23;
    /// The first record of the first flat branch; each further branch adds 10 000.
    const FLAT_DOMAIN: u32 = 701;
    static TRACING: Once = Once::new();

    async fn dependencies() -> EnvBasedTestDependencies {
        TRACING.call_once(|| {
            init_tracing_with_default_debug_env_filter(
                &TracingConfig::test_pretty_without_time("streaming-session-recovery")
                    .with_env_overrides(),
            )
        });
        // These tests own the processes, outside the shared API suite: killing a cluster must
        // not interrupt unrelated tests. All processes are managed by the test framework.
        EnvBasedTestDependencies::new(EnvBasedTestDependenciesConfig {
            worker_executor_cluster_size: 1,
            db_type: DbType::Sqlite,
            ..EnvBasedTestDependenciesConfig::new()
        })
        .await
        .expect("streaming recovery dependencies")
    }

    fn leaves(report: &SessionCheckpoint, topology: Topology) -> anyhow::Result<Vec<StreamId>> {
        let roots = report.result_streams()?;
        ensure!(
            roots.len() == if topology == Topology::Flat { 1 } else { 2 },
            "unexpected root count"
        );
        if topology != Topology::Nested {
            return Ok(roots);
        }
        roots
            .iter()
            .zip(["left", "right"])
            .map(|(root, label)| {
                let items = &report
                    .outputs
                    .get(root)
                    .context("missing root output")?
                    .items;
                ensure!(items.len() == 1, "root must introduce one labelled child");
                let value = items[0].value.as_ref().context("root omitted value")?;
                let Some(schema_value::Value::RecordValue(record)) = &value.value else {
                    anyhow::bail!("expected labelled nested record");
                };
                let actual =
                    SchemaValue::try_from(record.fields[0].clone()).map_err(anyhow::Error::msg)?;
                ensure!(
                    actual == SchemaValue::String(label.into()),
                    "branch label changed"
                );
                let Some(schema_value::Value::StreamReference(child)) = &record.fields[1].value
                else {
                    anyhow::bail!("nested record omitted child reference");
                };
                let id = items[0]
                    .new_stream_mappings
                    .iter()
                    .find(|mapping| mapping.transport_stream_id == child.stream_id)
                    .and_then(|mapping| mapping.handle.as_ref())
                    .and_then(|handle| handle.stream_id)
                    .context("nested item omitted child mapping")?;
                Ok((id.high_bits, id.low_bits))
            })
            .collect()
    }

    async fn prefix(
        session: &mut ReattachingSession,
        topology: Topology,
        expected: &[(u32, u32)],
    ) -> anyhow::Result<Vec<StreamId>> {
        loop {
            let report = session.checkpoint();
            let ready = report.result.is_some()
                && (topology != Topology::Nested
                    || report.result_streams()?.iter().all(|root| {
                        report.outputs.get(root).is_some_and(|output| {
                            !output.items.is_empty() && output.terminal.is_some()
                        })
                    }));
            if ready {
                let ids = leaves(report, topology)?;
                if ids.iter().zip(expected).all(|(id, (_, length))| {
                    report.outputs.get(id).is_some_and(|output| {
                        output.items.len() == (length / 4).clamp(1, 8) as usize
                    })
                }) {
                    ensure!(
                        ids.iter().all(|id| report.outputs[id].terminal.is_none()),
                        "gated output completed before the crash"
                    );
                    return Ok(ids);
                }
            }
            session.receive().await?;
        }
    }

    /// One gated invocation of the scenario: its agent, its session (live, disconnected or
    /// finished), the `(domain, length)` of each leaf output and the leaf streams.
    struct Branch<S> {
        agent: ParsedAgentKey,
        session: S,
        expected: Vec<(u32, u32)>,
        stream_ids: Vec<StreamId>,
    }

    impl<S> Branch<S> {
        /// The session, and the branch without it.
        fn split(self) -> (S, Branch<()>) {
            (
                self.session,
                Branch {
                    agent: self.agent,
                    session: (),
                    expected: self.expected,
                    stream_ids: self.stream_ids,
                },
            )
        }
    }

    impl Branch<()> {
        fn with_session<T>(self, session: T) -> Branch<T> {
            Branch {
                agent: self.agent,
                session,
                expected: self.expected,
                stream_ids: self.stream_ids,
            }
        }
    }

    /// The gated branches of a scenario and every gate they wait at, in creation order.
    struct GatedBranches {
        branches: Vec<Branch<ReattachingSession>>,
        gates: Vec<PromiseId>,
    }

    /// The scenario's component and user.
    struct Scenario {
        deps: EnvBasedTestDependencies,
        user: TestUserContext<EnvBasedTestDependencies>,
        component: ComponentDto,
        topology: Topology,
        method: &'static str,
    }

    /// Starts the gated invocations: two flat branches, or one sibling branch, each on a fresh
    /// agent with `historical_sessions` completed sessions, and reads each up to its gated
    /// prefix.
    async fn start_gated_branches(
        scenario: &Scenario,
        historical_sessions: usize,
    ) -> anyhow::Result<GatedBranches> {
        let Scenario {
            deps,
            user,
            component,
            topology,
            method,
        } = scenario;
        let topology = *topology;
        let mut branches = Vec::new();
        let mut gates = Vec::new();
        for branch in 0..if topology == Topology::Flat { 2 } else { 1 } {
            let agent = agent_key!("StreamingRpcTarget", uuid::Uuid::new_v4().to_string());
            for _ in 0..historical_sessions {
                ReattachingSession::start(
                    deps,
                    component,
                    &agent,
                    "benchmark_output",
                    data_value!(HISTORY_LENGTH, HISTORY_DOMAIN),
                    PHASE,
                )
                .await?
                .finish()
                .await?;
            }
            let left = user
                .invoke_and_await_agent(component, &agent, "create_output_gate", data_value!())
                .await?
                .into_typed::<PromiseId>()?;
            let (input, expected) = if topology == Topology::Flat {
                let length = 16 + branch * 8;
                let domain = FLAT_DOMAIN + branch * 10_000;
                (
                    data_value!(length, domain, left.clone()),
                    vec![(domain, length)],
                )
            } else {
                let right = user
                    .invoke_and_await_agent(component, &agent, "create_output_gate", data_value!())
                    .await?
                    .into_typed::<PromiseId>()?;
                gates.push(right.clone());
                let length = if historical_sessions == 0 { 8 } else { 32 };
                (
                    data_value!(length, left.clone(), right),
                    vec![(1000, length), (100_000, length + 3)],
                )
            };
            gates.push(left);
            let mut session =
                ReattachingSession::start(deps, component, &agent, method, input, PHASE).await?;
            let stream_ids = prefix(&mut session, topology, &expected).await?;
            branches.push(Branch {
                agent,
                session,
                expected,
                stream_ids,
            });
        }
        Ok(GatedBranches { branches, gates })
    }

    /// Kills the executor while every branch is gated, takes each session over on the restarted
    /// executor, and then releases the gates in reverse order.
    async fn crash_and_take_over(
        scenario: &Scenario,
        gated: GatedBranches,
    ) -> anyhow::Result<Vec<Branch<ReattachingSession>>> {
        let deps = &scenario.deps;
        // Both flat attachments (or all sibling branches) are active and gated at SIGKILL.
        kill_executors(deps, PHASE).await?;
        let disconnected: Vec<_> = gated
            .branches
            .into_iter()
            .map(|branch| {
                let (session, branch) = branch.split();
                branch.with_session(session.disconnect())
            })
            .collect();
        restart_executors(deps, PHASE).await?;
        let resumed = futures::future::try_join_all(disconnected.into_iter().map(|branch| async {
            let (checkpoint, branch) = branch.split();
            let session =
                ReattachingSession::resume(deps, checkpoint, ResumeOperation::Takeover, PHASE)
                    .await?;
            Ok::<_, anyhow::Error>(branch.with_session(session))
        }))
        .await?;
        // Every Takeover has been accepted and its epoch checked before either gate is released.
        for gate in gated.gates.iter().rev() {
            scenario
                .user
                .complete_promise(&scenario.component.environment_id, gate, Vec::new())
                .await?;
        }
        Ok(resumed)
    }

    /// Each resumed branch keeps its leaf streams and delivers every record once, with the
    /// records after the gated prefix in the takeover epoch.
    fn check_resumed_outputs(
        branch: &Branch<SessionCheckpoint>,
        topology: Topology,
    ) -> anyhow::Result<()> {
        let report = &branch.session;
        assert_eq!(leaves(report, topology)?, branch.stream_ids);
        assert_eq!(
            report.outputs.len(),
            if topology == Topology::Nested {
                4
            } else {
                branch.expected.len()
            }
        );
        for (id, (domain, length)) in branch.stream_ids.iter().zip(&branch.expected) {
            let output = &report.outputs[id];
            let values = output
                .values()?
                .into_iter()
                .map(|value| SchemaValue::try_from(value).map_err(anyhow::Error::msg))
                .collect::<anyhow::Result<Vec<_>>>()?;
            assert_eq!(
                values,
                (0..*length)
                    .map(|i| SchemaValue::U32(domain + i * 3))
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                output
                    .items
                    .iter()
                    .filter(|item| item.epoch == report.acceptance.as_ref().unwrap().epoch)
                    .count(),
                (length - (length / 4).clamp(1, 8)) as usize
            );
            let events = &report.attempts[1];
            assert!(events.sent <= events.accepted.unwrap());
            assert!(events.accepted.unwrap() <= events.first_items[id]);
            assert!(events.first_items[id] <= events.completed.unwrap());
        }
        Ok(())
    }

    fn finished_count(history: &[PublicOplogEntryWithIndex], method: &str) -> usize {
        history.iter().filter(|entry| matches!(&entry.entry,
            PublicOplogEntry::AgentInvocationFinished(finish) if finish.method_name.as_deref() == Some(method)
        )).count()
    }

    /// The branch's invocation started once and finished once in its agent's oplog. Returns
    /// the agent and that oplog.
    async fn check_oplog(
        scenario: &Scenario,
        branch: &Branch<SessionCheckpoint>,
    ) -> anyhow::Result<(OwnedAgentId, Vec<PublicOplogEntryWithIndex>)> {
        let user = &scenario.user;
        let report = &branch.session;
        let worker = lookup_keyed_agent(user, &scenario.component, &branch.agent).await?;
        let history = user.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let key = InvocationId::from(
            *report
                .acceptance
                .as_ref()
                .unwrap()
                .idempotency_key
                .as_ref()
                .unwrap(),
        );
        assert_eq!(history.iter().filter(|entry| matches!(&entry.entry,
            PublicOplogEntry::AgentInvocationStarted(start)
                if matches!(&start.invocation, PublicAgentInvocation::AgentMethodInvocation(invocation)
                    if invocation.invocation_id == key)
        )).count(), 1);
        assert_eq!(finished_count(&history, scenario.method), 1);
        Ok((worker, history))
    }

    /// After a second crash and one reconciliation interval, a new invocation on each agent
    /// adds no stream session record and does not finish the streaming method again.
    async fn check_no_new_session_records_after_second_restart(
        scenario: &Scenario,
        histories: &[(OwnedAgentId, Vec<PublicOplogEntryWithIndex>)],
        agents: &[ParsedAgentKey],
    ) -> anyhow::Result<()> {
        let Scenario {
            deps,
            user,
            component,
            method,
            ..
        } = scenario;
        kill_executors(deps, PHASE).await?;
        restart_executors(deps, PHASE).await?;
        tokio::time::sleep(RECONCILIATION_WAIT).await;
        for ((worker, before), agent) in histories.iter().zip(agents) {
            assert_eq!(
                user.invoke_and_await_agent(component, agent, "ping", data_value!())
                    .await?
                    .into_typed::<u64>()?,
                42
            );
            let after = user.get_oplog(worker, OplogIndex::INITIAL).await?;
            let session_records = |history: &[PublicOplogEntryWithIndex]| {
                history
                    .iter()
                    .filter(|entry| matches!(entry.entry, PublicOplogEntry::StreamSession(_)))
                    .map(|entry| entry.entry.clone())
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                session_records(before),
                session_records(&after),
                "finalized sessions acquired new lifecycle records after a second restart"
            );
            assert_eq!(finished_count(&after, method), 1);
        }
        Ok(())
    }

    async fn scenario(
        topology: Topology,
        second_restart: bool,
        historical_sessions: usize,
    ) -> anyhow::Result<()> {
        let deps = dependencies().await;
        let user = deps.user().await?;
        let (_, environment) = user.app_and_env().await?;
        let component = user
            .component(&environment.id, "golem_it_agent_rpc_rust_release")
            .name("golem-it:agent-rpc-rust")
            .unique()
            .store()
            .await?;
        let method = match topology {
            Topology::Flat => "benchmark_gated_output",
            Topology::Siblings => "benchmark_gated_siblings",
            Topology::Nested => "benchmark_gated_nested_siblings",
        };
        let scenario = Scenario {
            deps,
            user,
            component,
            topology,
            method,
        };

        let gated = start_gated_branches(&scenario, historical_sessions).await?;
        let resumed = crash_and_take_over(&scenario, gated).await?;
        let finished = futures::future::try_join_all(resumed.into_iter().map(|branch| async {
            let (session, branch) = branch.split();
            Ok::<_, anyhow::Error>(branch.with_session(session.finish().await?))
        }))
        .await?;

        let mut histories = Vec::new();
        for branch in &finished {
            check_resumed_outputs(branch, topology)?;
            histories.push(check_oplog(&scenario, branch).await?);
        }
        if second_restart {
            let agents: Vec<_> = finished.into_iter().map(|branch| branch.agent).collect();
            check_no_new_session_records_after_second_restart(&scenario, &histories, &agents)
                .await?;
        }
        Ok(())
    }

    #[test]
    #[timeout("8 minutes")]
    async fn durable_streaming_output_recovers_after_hard_crash() -> anyhow::Result<()> {
        scenario(Topology::Flat, false, 0).await
    }

    #[test]
    #[timeout("8 minutes")]
    async fn durable_streaming_output_stays_retired_after_second_restart() -> anyhow::Result<()> {
        scenario(Topology::Flat, true, 0).await
    }

    #[test]
    #[timeout("8 minutes")]
    async fn sibling_output_recovers_mid_production() -> anyhow::Result<()> {
        scenario(Topology::Siblings, false, 0).await
    }

    #[test]
    #[timeout("8 minutes")]
    async fn sibling_output_recovers_with_large_session_history() -> anyhow::Result<()> {
        scenario(Topology::Siblings, false, 129).await
    }

    #[test]
    #[timeout("8 minutes")]
    async fn nested_sibling_output_recovers_mid_production() -> anyhow::Result<()> {
        scenario(Topology::Nested, false, 0).await
    }
}
