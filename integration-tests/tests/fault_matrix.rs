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

//! The PR subset of the streaming fault matrix, and the self-checks of its injectors.
//!
//! Each row runs one fault against one path for each fixture in
//! [`integration_tests::fault_matrix::FIXTURES`] that supports the path, asserts the path
//! guarantee with the harness assertions, and asserts that the injector had its effect.
//! The suite owns its processes: the rows kill executors and worker services.

#[path = "custom_api/http_test_context.rs"]
mod http_test_context;

test_r::enable!();

#[test_r::sequential]
mod rows {
    use crate::http_test_context::HttpTestContext;
    use anyhow::{Context, ensure};
    use futures::StreamExt;
    use golem_api_grpc::proto::golem::worker::{
        ResumeOperation, ToolByteStreamRole, invocation_response, invocation_session_completion,
        stream_terminal,
    };
    use golem_client::model::ComponentDto;
    use golem_common::base_model::agent::AgentTypeName;
    use golem_common::base_model::type_id::TypeId;
    use golem_common::model::agent::{OwnedAgentId, ParsedAgentKey};
    use golem_common::model::durable_stream::StreamSessionRecord;
    use golem_common::model::oplog::{OplogIndex, PublicOplogEntry};
    use golem_common::model::{AgentId, PromiseId, RoutingTable};
    use golem_common::schema::{FromSchema, SchemaValue};
    use golem_common::{agent_key, data_value};
    use golem_schema::proto::golem::schema::SchemaValue as ProtoValue;
    use golem_service_support::tracing::{
        TracingConfig, init_tracing_with_default_debug_env_filter,
    };
    use golem_test_framework::components::worker_service::WorkerService;
    use golem_test_framework::components::worker_service::relayed::RelayedWorkerService;
    use golem_test_framework::components::worker_service::restartable::RestartableWorkerService;
    use golem_test_framework::config::dsl_impl::TestUserContext;
    use golem_test_framework::config::{
        DbType, EnvBasedTestDependencies, EnvBasedTestDependenciesConfig, TestDependencies,
    };
    use golem_test_framework::dsl::{TestDsl, TestDslExtended, poll_until, schema_value, within};
    use integration_tests::agents::{agent_type_id, keyed_agent_id};
    use integration_tests::cluster::{self, wait_for_routing};
    use integration_tests::fault_matrix::{
        Delivery, FIXTURE_AGENT_TYPE, FIXTURE_TOOL, FIXTURES, Fixture, InjectorEffect, Terminal,
        assert_fail_clean, assert_resumed,
    };
    use integration_tests::invocation_session::{
        OutputObservation, ReattachingSession, SessionCheckpoint, StreamId,
    };
    use integration_tests::sse::SseReader;
    use reqwest::StatusCode;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;
    use test_r::{test, test_dep, timeout};
    use tokio::net::TcpStream;
    use tokio::task::JoinHandle;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::http::HeaderValue;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

    const PHASE: Duration = Duration::from_secs(120);
    const COUNT: u32 = 12;
    const PAUSE_AFTER: u32 = 4;
    /// How often a streaming RPC row reads the caller's oplog for the consumed prefix.
    const CONSUME_POLL: Duration = Duration::from_millis(50);
    /// How often the deploy row reads the agent's component revision.
    const REVISION_POLL: Duration = Duration::from_millis(100);
    /// The pause between two Durable Streams reads that did not reach the awaited state.
    const DURABLE_READ_POLL: Duration = Duration::from_millis(50);
    /// How long a long-poll runs before the relay drops it, so that it waits at the tail.
    const LONG_POLL_SETTLE: Duration = Duration::from_millis(200);
    /// The delay between two records of the Durable Streams producer.
    const PRODUCER_DELAY_MS: u64 = 300;
    /// The producer delay of the long-poll row, long enough that a long-poll waits at the tail.
    const LONG_POLL_PRODUCER_DELAY_MS: u64 = 1_000;
    /// The records of a producer that runs for hours, so only the end of its output stops it.
    const ENDLESS: u32 = 90_000;
    /// How long a session whose connection the relay dropped has to fail.
    const DROP_OBSERVATION_TIMEOUT: Duration = Duration::from_secs(20);

    static RUN: AtomicU32 = AtomicU32::new(1);

    fn next_run() -> u32 {
        RUN.fetch_add(1, Ordering::Relaxed)
    }

    pub struct Matrix {
        deps: EnvBasedTestDependencies,
    }

    impl std::fmt::Debug for Matrix {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Matrix")
        }
    }

    #[test_dep(scope = PerWorker)]
    async fn matrix() -> Matrix {
        init_tracing_with_default_debug_env_filter(
            &TracingConfig::test_pretty_without_time("fault-matrix").with_env_overrides(),
        );
        // Two executors, so a streaming RPC row can kill the callee's executor alone.
        let deps = EnvBasedTestDependencies::new(EnvBasedTestDependenciesConfig {
            worker_executor_cluster_size: 2,
            db_type: DbType::Postgres,
            ..EnvBasedTestDependenciesConfig::new()
        })
        .await
        .expect("fault matrix dependencies");
        Matrix { deps }
    }

    // ---- Injectors -----------------------------------------------------------------------

    fn executor_pids(deps: &EnvBasedTestDependencies) -> Vec<Option<u32>> {
        deps.worker_executor_cluster()
            .to_vec()
            .iter()
            .map(|executor| executor.pid())
            .collect()
    }

    /// Executor kill and restart: every executor is killed, reaped and started again.
    async fn kill_executors(deps: &EnvBasedTestDependencies) -> anyhow::Result<Vec<Option<u32>>> {
        let before = executor_pids(deps);
        cluster::kill_executors(deps, PHASE).await?;
        Ok(before)
    }

    /// Only the routing wait is bounded by `PHASE`; the restart itself is not.
    async fn restart_executors(
        deps: &EnvBasedTestDependencies,
        before: Vec<Option<u32>>,
    ) -> anyhow::Result<InjectorEffect> {
        deps.worker_executor_cluster().restart_all().await;
        wait_for_routing(deps, PHASE).await?;
        Ok(InjectorEffect::ExecutorRestarted {
            before,
            after: executor_pids(deps),
        })
    }

    // ---- Fixture access ------------------------------------------------------------------

    struct Row {
        sdk: &'static str,
        user: TestUserContext<EnvBasedTestDependencies>,
        component: ComponentDto,
        /// The registry type ID of the fixture agent type in the row's environment.
        type_id: TypeId,
    }

    impl Row {
        /// The ID of the keyed fixture agent of `agent`, whether or not the agent exists.
        fn agent_id(&self, agent: &ParsedAgentKey) -> anyhow::Result<OwnedAgentId> {
            keyed_agent_id(&self.component, self.type_id, agent)
        }

        async fn open_gate(&self, gate: &PromiseId) -> anyhow::Result<()> {
            self.user
                .complete_promise(&self.component.environment_id, gate, Vec::new())
                .await?;
            Ok(())
        }
    }

    async fn row(deps: &EnvBasedTestDependencies, fixture: Fixture) -> anyhow::Result<Row> {
        let user = deps.user().await?;
        let (_, environment) = user.app_and_env().await?;
        let component = user
            .component(&environment.id, fixture.wasm)
            .name(fixture.component)
            .unique()
            .with_tool_agent_binding(FIXTURE_TOOL, FIXTURE_AGENT_TYPE)?
            .store()
            .await?;
        let type_id = agent_type_id(
            &user,
            &component,
            &AgentTypeName(FIXTURE_AGENT_TYPE.to_string()),
        )
        .await?;
        Ok(Row {
            sdk: fixture.sdk,
            user,
            component,
            type_id,
        })
    }

    fn agent(name: &str) -> ParsedAgentKey {
        agent_key!(FIXTURE_AGENT_TYPE, name.to_string())
    }

    fn fresh_agent() -> ParsedAgentKey {
        agent(&uuid::Uuid::new_v4().to_string())
    }

    async fn gate(row: &Row, agent: &ParsedAgentKey) -> anyhow::Result<PromiseId> {
        row.user
            .invoke_and_await_agent(&row.component, agent, "create_gate", data_value!())
            .await?
            .into_typed::<PromiseId>()
            .with_context(|| format!("{}: create_gate", row.sdk))
    }

    /// The one durable stream that the method result references.
    fn root(report: &SessionCheckpoint) -> anyhow::Result<StreamId> {
        match report.result_streams()?[..] {
            [id] => Ok(id),
            ref ids => anyhow::bail!("expected one result stream, got {ids:?}"),
        }
    }

    fn u32_value(value: ProtoValue) -> anyhow::Result<u32> {
        let value = SchemaValue::try_from(value).map_err(anyhow::Error::msg)?;
        u32::from_value(&value).map_err(|error| anyhow::anyhow!("expected a u32 record: {error}"))
    }

    fn delivery(output: &OutputObservation) -> anyhow::Result<Delivery> {
        let records = output
            .values()?
            .into_iter()
            .map(u32_value)
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(Delivery::new(records, terminal(output)?))
    }

    /// The records of a byte stream, each 4 big-endian bytes.
    fn byte_delivery(output: &OutputObservation) -> anyhow::Result<Delivery> {
        let bytes = output.bytes()?;
        ensure!(
            bytes.len() % 4 == 0,
            "the stream ended inside a record: {} bytes",
            bytes.len()
        );
        let records = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|record| u32::from_be_bytes(*record))
            .collect();
        Ok(Delivery::new(records, terminal(output)?))
    }

    fn terminal(output: &OutputObservation) -> anyhow::Result<Terminal> {
        Ok(
            match output
                .terminal
                .as_ref()
                .and_then(|terminal| terminal.response.as_ref())
            {
                None => Terminal::Open,
                Some(invocation_response::Response::StreamEnd(end)) => match end
                    .outcome
                    .as_ref()
                    .and_then(|outcome| outcome.terminal.as_ref())
                {
                    Some(stream_terminal::Terminal::Finished(_)) => Terminal::End,
                    Some(stream_terminal::Terminal::Failed(error)) => {
                        Terminal::Failed(format!("{:?}", error.error))
                    }
                    Some(stream_terminal::Terminal::ConsumerCancelled(cancelled)) => {
                        Terminal::Cancelled(cancelled.details.clone().unwrap_or_default())
                    }
                    None => anyhow::bail!("output stream end has no outcome"),
                },
                Some(other) => anyhow::bail!("unexpected output terminal {other:?}"),
            },
        )
    }

    /// A `produce` session whose producer waits at `gate` after `PAUSE_AFTER` records of
    /// `stream`.
    struct GatedRun {
        session: ReattachingSession,
        gate: PromiseId,
        stream: StreamId,
    }

    /// Starts `produce` over an invocation session and reads until the producer waits at its
    /// gate after `PAUSE_AFTER` records.
    async fn start_gated(
        deps: &EnvBasedTestDependencies,
        row: &Row,
        agent: &ParsedAgentKey,
        run: u32,
    ) -> anyhow::Result<GatedRun> {
        let gate = gate(row, agent).await?;
        let mut session = ReattachingSession::start(
            deps,
            &row.component,
            agent,
            "produce",
            data_value!(run, COUNT, PAUSE_AFTER, gate.clone()),
            PHASE,
        )
        .await?;
        loop {
            let report = session.checkpoint();
            if report.result.is_some() {
                let id = root(report)?;
                if report
                    .outputs
                    .get(&id)
                    .is_some_and(|output| output.items.len() == PAUSE_AFTER as usize)
                {
                    return Ok(GatedRun {
                        session,
                        gate,
                        stream: id,
                    });
                }
            }
            session.receive().await?;
        }
    }

    // ---- Injector self-checks ------------------------------------------------------------

    /// The ports of a worker service.
    #[derive(Debug, PartialEq)]
    struct Ports {
        http: u16,
        grpc: u16,
        custom_request: u16,
    }

    impl Ports {
        fn of(service: &RestartableWorkerService) -> Self {
            Self {
                http: service.http_port(),
                grpc: service.gprc_port(),
                custom_request: service.custom_request_port(),
            }
        }
    }

    #[test]
    #[timeout("6 minutes")]
    async fn worker_service_restart_keeps_ports_changes_process_and_spares_the_shared_service(
        matrix: &Matrix,
    ) -> anyhow::Result<()> {
        let deps = &matrix.deps;
        let fixture = FIXTURES[0];
        let service = Arc::new(RestartableWorkerService::start(deps).await?);
        let view = deps.with_worker_service(service.clone());
        let private = row(&view, fixture).await?;
        let shared = row(deps, fixture).await?;
        let agent = fresh_agent();
        let ports = Ports::of(&service);
        gate(&private, &agent).await?;
        let before = service
            .pid()
            .context("the private service is not running")?;

        service.kill().await;
        ensure!(
            service.pid().is_none(),
            "the killed service still has a process"
        );
        // The shared worker service of the other tests keeps serving while this one is down.
        gate(&shared, &agent).await?;
        service.restart().await;

        let after = service
            .pid()
            .context("the restarted service is not running")?;
        InjectorEffect::WorkerServiceRestarted { before, after }.ensure_happened()?;
        ensure!(
            ports == Ports::of(&service),
            "the restarted service moved to other ports"
        );
        // The client kept its address and reaches the new process.
        gate(&private, &agent).await?;
        gate(&shared, &agent).await?;
        Ok(())
    }

    #[test]
    #[timeout("4 minutes")]
    async fn relay_between_client_and_worker_service_resets_and_reconnects(
        matrix: &Matrix,
    ) -> anyhow::Result<()> {
        let deps = &matrix.deps;
        let relayed = Arc::new(RelayedWorkerService::start(deps.worker_service()).await?);
        let view = deps.with_worker_service(relayed.clone());
        let row = row(&view, FIXTURES[0]).await?;
        let agent = fresh_agent();
        let run = next_run();
        let GatedRun { mut session, .. } = start_gated(&view, &row, &agent, run).await?;
        let accepted = relayed.accepted_count();
        ensure!(accepted > 0, "the client did not connect through the relay");
        let resets = relayed.drop_connections().await;
        InjectorEffect::ClientDropped { resets }.ensure_happened()?;
        ensure!(relayed.reset_count() == resets);
        // The open session observes the drop as an error, not as a hang or a clean end.
        let observed = within(
            DROP_OBSERVATION_TIMEOUT,
            "the dropped session to fail",
            session.receive(),
        )
        .await;
        ensure!(
            matches!(observed, Ok(Err(_))),
            "the dropped session did not fail promptly: {observed:?}"
        );
        // New connections succeed after the drop. The gated agent is still busy, so the check
        // invokes another agent.
        gate(&row, &fresh_agent()).await?;
        ensure!(relayed.accepted_count() > accepted);
        Ok(())
    }

    // ---- No-fault runs of each fixture -----------------------------------------------------

    /// Writes `COUNT` records through an open gate, on a fresh agent, and returns that agent.
    async fn write_phase(
        deps: &EnvBasedTestDependencies,
        row: &Row,
    ) -> anyhow::Result<ParsedAgentKey> {
        let sdk = row.sdk;
        let run = next_run();
        let agent = fresh_agent();
        let gate = gate(row, &agent).await?;
        let report = ReattachingSession::start(
            deps,
            &row.component,
            &agent,
            "produce",
            data_value!(run, COUNT, COUNT, gate),
            PHASE,
        )
        .await?
        .finish()
        .await?;
        let root_id = root(&report).with_context(|| format!("{sdk}: write"))?;
        assert_resumed(run, COUNT, &delivery(&report.outputs[&root_id])?)
            .with_context(|| format!("{sdk}: write"))?;
        Ok(agent)
    }

    /// A producer that fails after `PAUSE_AFTER` records, on its own agent: an SDK that traps
    /// on a failed stream leaves the agent failed.
    async fn error_phase(deps: &EnvBasedTestDependencies, row: &Row) -> anyhow::Result<()> {
        let sdk = row.sdk;
        let run = next_run();
        let report = ReattachingSession::start(
            deps,
            &row.component,
            &fresh_agent(),
            "produce_then_fail",
            data_value!(run, PAUSE_AFTER),
            PHASE,
        )
        .await?
        .complete()
        .await?;
        // A producer failure may also fail the invocation, so the session can end without a
        // method result and without an output terminal; the invocation failure is then the
        // terminal.
        let mut failed = match report.outputs.iter().collect::<Vec<_>>()[..] {
            [(_, output)] => delivery(output)?,
            [] => Delivery::new(Vec::new(), Terminal::Open),
            _ => anyhow::bail!(
                "{sdk}: error: expected one output, got {:?}",
                report.outputs
            ),
        };
        if let (Terminal::Open, Some(invocation_session_completion::Outcome::Failure(failure))) = (
            &failed.terminal,
            report.completion.as_ref().and_then(|c| c.outcome.as_ref()),
        ) {
            failed.terminal = Terminal::Failed(failure.message.clone());
        }
        let delivered = assert_fail_clean(run, &failed).with_context(|| format!("{sdk}: error"))?;
        ensure!(
            delivered <= PAUSE_AFTER as usize,
            "{sdk}: error delivered more than the prefix: {failed:?}"
        );
        Ok(())
    }

    /// The consumer cancels the output while the producer waits at its gate, on `agent`.
    async fn cancel_phase(
        deps: &EnvBasedTestDependencies,
        row: &Row,
        agent: &ParsedAgentKey,
    ) -> anyhow::Result<()> {
        let sdk = row.sdk;
        let run = next_run();
        let GatedRun {
            mut session,
            gate,
            stream,
        } = start_gated(deps, row, agent, run).await?;
        session.cancel_output(stream).await?;
        row.open_gate(&gate).await?;
        let report = session.complete().await?;
        let cancelled = delivery(&report.outputs[&stream])?;
        ensure!(
            matches!(cancelled.terminal, Terminal::Cancelled(_)),
            "{sdk}: a cancelled output ended with {:?}",
            cancelled.terminal
        );
        assert_fail_clean(run, &cancelled).with_context(|| format!("{sdk}: cancel"))?;
        Ok(())
    }

    /// `agent` reads a second fixture agent's stream to its end, and drops it after
    /// `PAUSE_AFTER` records.
    async fn read_and_drop_phase(row: &Row, agent: &ParsedAgentKey) -> anyhow::Result<()> {
        let sdk = row.sdk;
        for keep in [COUNT, PAUSE_AFTER] {
            let run = next_run();
            let target = uuid::Uuid::new_v4().to_string();
            let read = row
                .user
                .invoke_and_await_agent(
                    &row.component,
                    agent,
                    "pipe",
                    data_value!(target, run, COUNT, keep),
                )
                .await?
                .into_typed::<Vec<u32>>()?;
            assert_resumed(run, keep, &Delivery::new(read, Terminal::End))
                .with_context(|| format!("{sdk}: read and drop with keep {keep}"))?;
        }
        Ok(())
    }

    #[test]
    #[timeout("8 minutes")]
    async fn each_fixture_follows_the_contract_without_faults(
        matrix: &Matrix,
    ) -> anyhow::Result<()> {
        let deps = &matrix.deps;
        for &fixture in FIXTURES {
            let row = row(deps, fixture).await?;
            let agent = write_phase(deps, &row).await?;
            error_phase(deps, &row).await?;
            cancel_phase(deps, &row, &agent).await?;
            read_and_drop_phase(&row, &agent).await?;
        }
        Ok(())
    }

    // ---- PR subset: invocation session output ----------------------------------------------

    #[test]
    #[timeout("8 minutes")]
    async fn invocation_session_output_survives_executor_kill(
        matrix: &Matrix,
    ) -> anyhow::Result<()> {
        let deps = &matrix.deps;
        for &fixture in FIXTURES {
            let row = row(deps, fixture).await?;
            let agent = fresh_agent();
            let run = next_run();
            let gated = start_gated(deps, &row, &agent, run).await?;
            let before = kill_executors(deps).await?;
            let checkpoint = gated.session.disconnect();
            let effect = restart_executors(deps, before).await?;
            let (resumed, _) =
                ReattachingSession::reattach(deps, checkpoint, ResumeOperation::Takeover, PHASE)
                    .await?;
            row.open_gate(&gated.gate).await?;
            let report = resumed.finish().await?;
            effect.ensure_happened()?;
            assert_resumed(run, COUNT, &delivery(&report.outputs[&gated.stream])?)
                .with_context(|| format!("{}: executor kill", fixture.sdk))?;
        }
        Ok(())
    }

    #[test]
    #[timeout("8 minutes")]
    async fn invocation_session_output_survives_worker_service_restart(
        matrix: &Matrix,
    ) -> anyhow::Result<()> {
        let deps = &matrix.deps;
        let service = Arc::new(RestartableWorkerService::start(deps).await?);
        let view = deps.with_worker_service(service.clone());
        for &fixture in FIXTURES {
            let row = row(&view, fixture).await?;
            let agent = fresh_agent();
            let run = next_run();
            let gated = start_gated(&view, &row, &agent, run).await?;
            let before = service.pid().context("the service is not running")?;
            service.restart().await;
            let after = service.pid().context("the service did not restart")?;
            let checkpoint = gated.session.disconnect();
            let (resumed, _) =
                ReattachingSession::reattach(&view, checkpoint, ResumeOperation::Resume, PHASE)
                    .await?;
            row.open_gate(&gated.gate).await?;
            let report = resumed.finish().await?;
            InjectorEffect::WorkerServiceRestarted { before, after }.ensure_happened()?;
            assert_resumed(run, COUNT, &delivery(&report.outputs[&gated.stream])?)
                .with_context(|| format!("{}: worker-service restart", fixture.sdk))?;
        }
        Ok(())
    }

    #[test]
    #[timeout("8 minutes")]
    async fn invocation_session_output_survives_modelled_browser_reload(
        matrix: &Matrix,
    ) -> anyhow::Result<()> {
        let deps = &matrix.deps;
        let relayed = Arc::new(RelayedWorkerService::start(deps.worker_service()).await?);
        let view = deps.with_worker_service(relayed.clone());
        for &fixture in FIXTURES {
            let row = row(&view, fixture).await?;
            let agent = fresh_agent();
            let run = next_run();
            let gated = start_gated(&view, &row, &agent, run).await?;
            let epoch_before = gated
                .session
                .checkpoint()
                .acceptance
                .as_ref()
                .unwrap()
                .epoch;
            // The reload: the client loses its connection, then attaches with its saved session.
            let resets = relayed.drop_connections().await;
            let saved = gated.session.disconnect();
            let (resumed, _) =
                ReattachingSession::reattach(&view, saved, ResumeOperation::Takeover, PHASE)
                    .await?;
            let epoch_after = resumed.checkpoint().acceptance.as_ref().unwrap().epoch;
            row.open_gate(&gated.gate).await?;
            let report = resumed.finish().await?;
            InjectorEffect::ClientDropped { resets }.ensure_happened()?;
            InjectorEffect::BrowserReloaded {
                resets,
                epoch_before,
                epoch_after,
            }
            .ensure_happened()?;
            assert_resumed(run, COUNT, &delivery(&report.outputs[&gated.stream])?)
                .with_context(|| format!("{}: modelled browser reload", fixture.sdk))?;
        }
        Ok(())
    }

    #[test]
    #[timeout("8 minutes")]
    async fn invocation_session_output_survives_deploy_mid_stream(
        matrix: &Matrix,
    ) -> anyhow::Result<()> {
        let deps = &matrix.deps;
        for &fixture in FIXTURES {
            let row = row(deps, fixture).await?;
            let agent = fresh_agent();
            let agent_id = row.agent_id(&agent)?;
            let run = next_run();
            let GatedRun {
                mut session,
                gate,
                stream,
            } = start_gated(deps, &row, &agent, run).await?;
            ensure!(
                gate.agent_id == agent_id.agent_id,
                "{}: the gate names agent {}, not the keyed agent {}",
                fixture.sdk,
                gate.agent_id,
                agent_id.agent_id
            );
            let before = row
                .user
                .get_worker_metadata(&agent_id)
                .await?
                .component_revision;
            // The new revision runs the same code; only its environment differs.
            let updated = row
                .user
                .update_component_with_env(
                    &row.component.id,
                    FIXTURE_AGENT_TYPE,
                    fixture.wasm,
                    &[("FAULT_MATRIX_DEPLOY".to_string(), run.to_string())],
                )
                .await?;
            row.user
                .auto_update_worker(&agent_id, updated.revision, false)
                .await?;
            row.open_gate(&gate).await?;
            // The update is requested while the session is open and the producer is gated.
            ensure!(
                session.checkpoint().completion.is_none(),
                "the invocation completed before the deploy"
            );
            session.receive().await?;
            let report = session.finish().await?;
            let after = within(
                PHASE,
                "the updated revision",
                poll_until(PHASE, REVISION_POLL, "the updated revision", || async {
                    let revision = row
                        .user
                        .get_worker_metadata(&agent_id)
                        .await?
                        .component_revision;
                    Ok(if revision == updated.revision {
                        Ok(revision)
                    } else {
                        Err(format!("revision {revision}"))
                    })
                }),
            )
            .await??;
            InjectorEffect::Deployed {
                before: before.get(),
                after: after.get(),
            }
            .ensure_happened()?;
            assert_resumed(run, COUNT, &delivery(&report.outputs[&stream])?)
                .with_context(|| format!("{}: deploy mid-stream", fixture.sdk))?;
        }
        Ok(())
    }

    // ---- PR subset: tool command stdout ----------------------------------------------------

    fn stdout(report: &SessionCheckpoint) -> anyhow::Result<StreamId> {
        let id = report
            .acceptance
            .as_ref()
            .context("the tool session was not accepted")?
            .stream_mappings
            .iter()
            .find(|mapping| {
                mapping.tool_byte_stream_role == Some(ToolByteStreamRole::Stdout as i32)
            })
            .and_then(|mapping| mapping.handle.as_ref())
            .and_then(|handle| handle.stream_id)
            .context("the tool session has no stdout")?;
        Ok((id.high_bits, id.low_bits))
    }

    #[test]
    #[timeout("8 minutes")]
    async fn tool_command_stdout_survives_executor_kill(matrix: &Matrix) -> anyhow::Result<()> {
        let deps = &matrix.deps;
        for &fixture in FIXTURES {
            let row = row(deps, fixture).await?;
            let agent = fresh_agent();
            let run = next_run();
            let gate = gate(&row, &agent).await?;
            let mut session = ReattachingSession::start_tool(
                deps,
                &row.component,
                gate.agent_id,
                gate.fingerprint,
                FIXTURE_TOOL,
                &["produce"],
                vec![
                    ("run", schema_value(&run)),
                    ("count", schema_value(&COUNT)),
                    ("pause_after", schema_value(&PAUSE_AFTER)),
                    ("gate", schema_value(&gate)),
                ],
                PHASE,
            )
            .await?;
            let id = stdout(session.checkpoint())?;
            // The command waits at its gate after `PAUSE_AFTER` records of 4 bytes each.
            while session.checkpoint().outputs.get(&id).map_or(0, |output| {
                output.items.iter().map(|item| item.packed_u8.len()).sum()
            }) < 4 * PAUSE_AFTER as usize
            {
                session.receive().await?;
            }
            let before = kill_executors(deps).await?;
            let checkpoint = session.disconnect();
            let effect = restart_executors(deps, before).await?;
            let (resumed, _) =
                ReattachingSession::reattach(deps, checkpoint, ResumeOperation::Takeover, PHASE)
                    .await?;
            row.open_gate(&gate).await?;
            let report = resumed.finish().await?;
            effect.ensure_happened()?;
            assert_resumed(run, COUNT, &byte_delivery(&report.outputs[&id])?)
                .with_context(|| format!("{}: tool stdout executor kill", fixture.sdk))?;
        }
        Ok(())
    }

    // ---- PR subset: streaming RPC ----------------------------------------------------------

    fn executor_index(
        deps: &EnvBasedTestDependencies,
        table: &RoutingTable,
        agent: &AgentId,
    ) -> anyhow::Result<usize> {
        let pod = table.lookup(agent).context("the agent has no executor")?;
        deps.worker_executor_cluster()
            .to_vec()
            .iter()
            .position(|executor| executor.grpc_port() == pod.port)
            .context("the agent's executor is not in the cluster")
    }

    /// Waits until the caller's oplog records that it consumed the first `PAUSE_AFTER` records
    /// of the remote stream, while the stream has no terminal and the call is still running.
    async fn wait_for_consumed_prefix<T>(
        user: &TestUserContext<EnvBasedTestDependencies>,
        caller: &OwnedAgentId,
        call: &JoinHandle<T>,
    ) -> anyhow::Result<()> {
        within(
            PHASE,
            "the consumed prefix",
            poll_until(PHASE, CONSUME_POLL, "the consumed prefix", || async {
                ensure!(!call.is_finished(), "read_remote finished before the fault");
                // The caller has no oplog until the spawned call creates it.
                if user.get_worker_metadata_opt(caller).await?.is_none() {
                    return Ok(Err("the caller does not exist yet".to_string()));
                }
                let history = user.get_oplog(caller, OplogIndex::INITIAL).await?;
                let mut consumed = 0;
                for entry in history {
                    let PublicOplogEntry::StreamSession(params) = &entry.entry else {
                        continue;
                    };
                    match StreamSessionRecord::from_value(params.record.value())
                        .map_err(|error| anyhow::anyhow!("{error:?}"))?
                    {
                        StreamSessionRecord::ConsumerItemValue(item)
                            if item.reobserves.is_none() =>
                        {
                            consumed += item.logical_item_count();
                        }
                        StreamSessionRecord::ConsumerTerminal(_) => {
                            anyhow::bail!("the caller read the stream terminal before the fault")
                        }
                        _ => {}
                    }
                }
                ensure!(
                    consumed <= PAUSE_AFTER as usize,
                    "the caller read {consumed} records past a closed gate"
                );
                Ok(if consumed == PAUSE_AFTER as usize {
                    Ok(())
                } else {
                    Err(format!("consumed {consumed} records"))
                })
            }),
        )
        .await?
    }

    #[test]
    #[timeout("8 minutes")]
    async fn streaming_rpc_output_survives_callee_executor_kill(
        matrix: &Matrix,
    ) -> anyhow::Result<()> {
        let deps = &matrix.deps;
        for &fixture in FIXTURES {
            let row = row(deps, fixture).await?;
            let table = deps.shard_manager().get_routing_table().await?;
            let (caller, target, callee_index, caller_index) = (0..10_000)
                .find_map(|index| {
                    let name = format!("rpc-{}-{index}", uuid::Uuid::new_v4());
                    let caller = agent(&format!("{name}-caller"));
                    let target = format!("{name}-target");
                    let caller_id = row.agent_id(&caller).ok()?;
                    let target_id = row.agent_id(&agent(&target)).ok()?;
                    let caller_index = executor_index(deps, &table, &caller_id.agent_id).ok()?;
                    let callee_index = executor_index(deps, &table, &target_id.agent_id).ok()?;
                    (caller_index != callee_index).then_some((
                        caller,
                        target,
                        callee_index,
                        caller_index,
                    ))
                })
                .context("no caller and callee on different executors")?;
            let run = next_run();
            let gate = gate(&row, &agent(&target)).await?;
            let call = {
                let user = row.user.clone();
                let component = row.component.clone();
                let caller = caller.clone();
                let input = data_value!(target.clone(), run, COUNT, PAUSE_AFTER, gate.clone());
                tokio::spawn(async move {
                    user.invoke_and_await_agent(&component, &caller, "read_remote", input)
                        .await
                })
            };
            // The callee's producer cannot finish before the gate opens, so the stream is still
            // open when its executor dies, and the caller has already read the prefix.
            let caller_id = row.agent_id(&caller)?;
            wait_for_consumed_prefix(&row.user, &caller_id, &call)
                .await
                .with_context(|| format!("{}: RPC prefix before the kill", fixture.sdk))?;
            let pids = executor_pids(deps);
            let executors = deps.worker_executor_cluster();
            executors.stop(callee_index).await;
            executors.start(callee_index).await;
            wait_for_routing(deps, PHASE).await?;
            let after = executor_pids(deps);
            InjectorEffect::ExecutorRestarted {
                before: vec![pids[callee_index]],
                after: vec![after[callee_index]],
            }
            .ensure_happened()?;
            ensure!(
                pids[caller_index] == after[caller_index],
                "the caller's executor restarted too"
            );
            row.open_gate(&gate).await?;
            let read = call.await??.into_typed::<Vec<u32>>()?;
            assert_resumed(run, COUNT, &Delivery::new(read, Terminal::End))
                .with_context(|| format!("{}: callee executor kill", fixture.sdk))?;
        }
        Ok(())
    }

    // ---- PR subset: Durable Streams output read --------------------------------------------

    struct DurableRead {
        path: String,
        offset: String,
        records: Vec<u32>,
        closed: bool,
    }

    async fn open_durable_stream(
        context: &HttpTestContext,
        run: u32,
        delay_ms: u64,
    ) -> anyhow::Result<DurableRead> {
        let session = uuid::Uuid::new_v4();
        let path = format!(
            "/fault-matrix/{session}/numbered/{run}/{COUNT}/invocations/{session}/streams/$result?delay_ms={delay_ms}"
        );
        let created = context
            .client
            .put(context.base_url.join(&path)?)
            .send()
            .await?;
        ensure!(
            created.status() == StatusCode::CREATED,
            "session create returned {}",
            created.status()
        );
        Ok(DurableRead {
            path,
            offset: "-1".to_string(),
            records: Vec::new(),
            closed: false,
        })
    }

    /// A complete read response: the transport delivered its status, headers and body.
    struct DurablePage {
        status: StatusCode,
        headers: reqwest::header::HeaderMap,
        body: bytes::Bytes,
    }

    impl DurablePage {
        async fn receive(response: reqwest::Response) -> reqwest::Result<Self> {
            let status = response.status();
            let headers = response.headers().clone();
            let body = response.bytes().await?;
            Ok(Self {
                status,
                headers,
                body,
            })
        }
    }

    impl DurableRead {
        /// The URL of one read from the current offset. `long_poll` waits for data at the tail.
        fn url(&self, context: &HttpTestContext, long_poll: bool) -> anyhow::Result<reqwest::Url> {
            let live = if long_poll { "&live=long-poll" } else { "" };
            Ok(context
                .base_url
                .join(&format!("{}&offset={}{live}", self.path, self.offset))?)
        }

        async fn read(&mut self, context: &HttpTestContext, long_poll: bool) -> anyhow::Result<()> {
            let response = context
                .client
                .get(self.url(context, long_poll)?)
                .send()
                .await?;
            self.apply(DurablePage::receive(response).await?)
        }

        /// Appends the records of a page and moves to its next offset.
        fn apply(&mut self, page: DurablePage) -> anyhow::Result<()> {
            ensure!(
                page.status == StatusCode::OK || page.status == StatusCode::NO_CONTENT,
                "read returned {}",
                page.status
            );
            let header = |name: &str| {
                page.headers
                    .get(name)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string)
            };
            let next = header("stream-next-offset").context("read omitted its next offset")?;
            let closed = header("stream-closed").as_deref() == Some("true");
            if page.status == StatusCode::OK {
                let items: Vec<u32> = serde_json::from_slice(&page.body)?;
                self.records.extend(items);
            }
            self.offset = next;
            self.closed = closed;
            Ok(())
        }

        async fn read_until(
            &mut self,
            context: &HttpTestContext,
            done: impl Fn(&Self) -> bool,
        ) -> anyhow::Result<()> {
            within(PHASE, "the Durable Streams read", async {
                while !done(self) {
                    self.read(context, false).await?;
                    if !done(self) {
                        tokio::time::sleep(DURABLE_READ_POLL).await;
                    }
                }
                Ok::<_, anyhow::Error>(())
            })
            .await?
        }

        fn delivery(&self) -> Delivery {
            Delivery::new(
                self.records.clone(),
                if self.closed {
                    Terminal::End
                } else {
                    Terminal::Open
                },
            )
        }
    }

    async fn durable_context(
        deps: &EnvBasedTestDependencies,
        fixture: Fixture,
    ) -> anyhow::Result<HttpTestContext> {
        HttpTestContext::builder(fixture.wasm, fixture.component)
            .agents([FIXTURE_AGENT_TYPE])
            .build(deps)
            .await
    }

    fn durable_fixtures() -> impl Iterator<Item = Fixture> {
        FIXTURES
            .iter()
            .copied()
            .filter(|fixture| fixture.durable_streams)
    }

    #[test]
    #[timeout("8 minutes")]
    async fn durable_streams_read_survives_executor_kill(matrix: &Matrix) -> anyhow::Result<()> {
        let deps = &matrix.deps;
        for fixture in durable_fixtures() {
            let context = durable_context(deps, fixture).await?;
            let run = next_run();
            let mut read = open_durable_stream(&context, run, PRODUCER_DELAY_MS).await?;
            read.read_until(&context, |read| read.records.len() >= PAUSE_AFTER as usize)
                .await?;
            ensure!(!read.closed, "the stream closed before the fault");
            let before = kill_executors(deps).await?;
            let effect = restart_executors(deps, before).await?;
            read.read_until(&context, |read| read.closed).await?;
            effect.ensure_happened()?;
            assert_resumed(run, COUNT, &read.delivery())
                .with_context(|| format!("{}: Durable Streams executor kill", fixture.sdk))?;
        }
        Ok(())
    }

    /// One attempt of a client that keeps the last event ID to read an `sse` route to its end. The
    /// client retries every refusal, which an `EventSource` does not. Stops early once it has
    /// `limit` records.
    async fn read_events(
        context: &HttpTestContext,
        path: &str,
        last_event_id: &mut Option<String>,
        records: &mut Vec<u32>,
        limit: usize,
    ) -> anyhow::Result<Terminal> {
        let mut request = context.client.get(context.base_url.join(path)?);
        if let Some(id) = &last_event_id {
            request = request.header("last-event-id", id);
        }
        let response = request.send().await?;
        ensure!(
            response.status() == StatusCode::OK,
            "the sse route returned {}",
            response.status()
        );
        let mut events = SseReader::new(response);
        while records.len() < limit {
            let Some(event) = events.next().await? else {
                break;
            };
            last_event_id.clone_from(&event.id);
            match event.name.as_deref() {
                None if event.data.is_none() => {}
                None => records.push(serde_json::from_value(event.json()?)?),
                Some("end") => return Ok(Terminal::End),
                Some("failure") => return Ok(Terminal::Failed(event.json()?.to_string())),
                Some(name) => anyhow::bail!("unexpected event {name}"),
            }
        }
        Ok(Terminal::Open)
    }

    #[test]
    #[timeout("8 minutes")]
    async fn sse_route_resumes_after_executor_kill(matrix: &Matrix) -> anyhow::Result<()> {
        let deps = &matrix.deps;
        for fixture in durable_fixtures() {
            let context = durable_context(deps, fixture).await?;
            let run = next_run();
            let name = uuid::Uuid::new_v4();
            let path = format!(
                "/fault-matrix/{name}/numbered-events/{run}/{COUNT}?delay_ms={PRODUCER_DELAY_MS}"
            );
            let (mut id, mut records) = (None, Vec::new());
            let open =
                read_events(&context, &path, &mut id, &mut records, PAUSE_AFTER as usize).await?;
            ensure!(open == Terminal::Open, "the stream ended before the fault");
            let before = kill_executors(deps).await?;
            let effect = restart_executors(deps, before).await?;
            let terminal = within(PHASE, "the resumed event stream", async {
                loop {
                    match read_events(&context, &path, &mut id, &mut records, usize::MAX).await {
                        Ok(Terminal::Open) => {}
                        Ok(terminal) => return terminal,
                        Err(error) => tracing::info!("the event stream broke: {error}"),
                    }
                    tokio::time::sleep(DURABLE_READ_POLL).await;
                }
            })
            .await?;
            effect.ensure_happened()?;
            assert_resumed(run, COUNT, &Delivery::new(records, terminal))
                .with_context(|| format!("{}: sse route executor kill", fixture.sdk))?;
        }
        Ok(())
    }

    /// One client of the `webSocket` route, and the records that it received.
    struct NumberedMessages {
        socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
        records: Vec<u32>,
    }

    impl NumberedMessages {
        /// Connects to the agent `name`, which writes the records 1..=count of `run`.
        async fn connect(
            context: &HttpTestContext,
            name: uuid::Uuid,
            run: u32,
            count: u32,
        ) -> anyhow::Result<Self> {
            let mut url = context.base_url.join(&format!(
                "/fault-matrix/{name}/numbered-messages/{run}/{count}?delay_ms={PRODUCER_DELAY_MS}"
            ))?;
            url.set_scheme("ws")
                .map_err(|()| anyhow::anyhow!("the base URL has no WebSocket form"))?;
            let mut request = url.as_str().into_client_request()?;
            request.headers_mut().insert(
                "Host",
                HeaderValue::from_bytes(context.host_header.as_bytes())?,
            );
            let (socket, _) = within(PHASE, "the handshake", connect_async(request)).await??;
            Ok(Self {
                socket,
                records: Vec::new(),
            })
        }

        /// Reads until the client has `limit` records or the connection ends.
        async fn read(&mut self, limit: usize) -> anyhow::Result<Terminal> {
            within(PHASE, "the messages of the route", async {
                while self.records.len() < limit {
                    match self.socket.next().await {
                        Some(Ok(Message::Text(text))) => self.records.push(text.parse()?),
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                        Some(Ok(Message::Close(Some(frame))))
                            if frame.code == CloseCode::Normal =>
                        {
                            return Ok(Terminal::End);
                        }
                        Some(Ok(message)) => return Ok(Terminal::Failed(message.to_string())),
                        Some(Err(error)) => return Ok(Terminal::Failed(error.to_string())),
                        None => return Ok(Terminal::Failed("the socket ended".into())),
                    }
                }
                Ok(Terminal::Open)
            })
            .await?
        }

        async fn read_to_end(mut self) -> anyhow::Result<Delivery> {
            let terminal = self.read(usize::MAX).await?;
            Ok(Delivery::new(self.records, terminal))
        }
    }

    /// Checks that `lost` ended without a gap, and that a new connection gets a new invocation.
    /// The agent is serial and `lost` had an endless producer, so the new invocation runs only
    /// after the loss ended the output of the old one.
    async fn assert_reconnection_replaces(
        context: &HttpTestContext,
        name: uuid::Uuid,
        run: u32,
        lost: NumberedMessages,
    ) -> anyhow::Result<()> {
        let delivered = assert_fail_clean(run, &lost.read_to_end().await?)?;
        ensure!(delivered >= PAUSE_AFTER as usize, "the client lost records");
        let run = next_run();
        let reconnected = NumberedMessages::connect(context, name, run, COUNT).await?;
        assert_resumed(run, COUNT, &reconnected.read_to_end().await?)?;
        Ok(())
    }

    #[test]
    #[timeout("8 minutes")]
    async fn web_socket_route_survives_executor_kill(matrix: &Matrix) -> anyhow::Result<()> {
        let deps = &matrix.deps;
        for fixture in durable_fixtures() {
            let context = durable_context(deps, fixture).await?;
            let run = next_run();
            let mut messages =
                NumberedMessages::connect(&context, uuid::Uuid::new_v4(), run, COUNT).await?;
            let open = messages.read(PAUSE_AFTER as usize).await?;
            ensure!(
                open == Terminal::Open,
                "the connection ended before the fault"
            );
            let before = kill_executors(deps).await?;
            let effect = restart_executors(deps, before).await?;
            let delivery = messages.read_to_end().await?;
            effect.ensure_happened()?;
            assert_resumed(run, COUNT, &delivery)
                .with_context(|| format!("{}: webSocket route executor kill", fixture.sdk))?;
        }
        Ok(())
    }

    #[test]
    #[timeout("8 minutes")]
    async fn web_socket_route_fails_clean_on_client_drop(matrix: &Matrix) -> anyhow::Result<()> {
        let deps = &matrix.deps;
        let relayed = Arc::new(RelayedWorkerService::start(deps.worker_service()).await?);
        let view = deps.with_worker_service(relayed.clone());
        for fixture in durable_fixtures() {
            let context = durable_context(&view, fixture).await?;
            let (name, run) = (uuid::Uuid::new_v4(), next_run());
            let mut messages = NumberedMessages::connect(&context, name, run, ENDLESS).await?;
            let open = messages.read(PAUSE_AFTER as usize).await?;
            ensure!(
                open == Terminal::Open,
                "the connection ended before the fault"
            );
            let resets = relayed.drop_connections().await;
            InjectorEffect::ClientDropped { resets }.ensure_happened()?;
            assert_reconnection_replaces(&context, name, run, messages)
                .await
                .with_context(|| format!("{}: webSocket route client drop", fixture.sdk))?;
        }
        Ok(())
    }

    #[test]
    #[timeout("8 minutes")]
    async fn web_socket_route_fails_clean_on_worker_service_restart(
        matrix: &Matrix,
    ) -> anyhow::Result<()> {
        let deps = &matrix.deps;
        let service = Arc::new(RestartableWorkerService::start(deps).await?);
        let view = deps.with_worker_service(service.clone());
        for fixture in durable_fixtures() {
            let context = durable_context(&view, fixture).await?;
            let (name, run) = (uuid::Uuid::new_v4(), next_run());
            let mut messages = NumberedMessages::connect(&context, name, run, ENDLESS).await?;
            let open = messages.read(PAUSE_AFTER as usize).await?;
            ensure!(
                open == Terminal::Open,
                "the connection ended before the fault"
            );
            let before = service.pid().context("the service is not running")?;
            service.restart().await;
            let after = service.pid().context("the service did not restart")?;
            InjectorEffect::WorkerServiceRestarted { before, after }.ensure_happened()?;
            assert_reconnection_replaces(&context, name, run, messages)
                .await
                .with_context(|| {
                    format!("{}: webSocket route worker-service restart", fixture.sdk)
                })?;
        }
        Ok(())
    }

    /// Creates the session `location` and returns its invocation ID.
    async fn create_session(
        context: &HttpTestContext,
        location: &str,
        expected: StatusCode,
    ) -> anyhow::Result<String> {
        let created = context
            .client
            .put(context.base_url.join(location)?)
            .send()
            .await?;
        ensure!(
            created.status() == expected,
            "session create returned {}, not {expected}",
            created.status()
        );
        Ok(created
            .headers()
            .get("golem-invocation-id")
            .context("the create has no invocation ID")?
            .to_str()?
            .to_string())
    }

    /// The manifest of the session `location` once its invocation has an outcome.
    async fn ended_manifest(
        context: &HttpTestContext,
        location: &str,
    ) -> anyhow::Result<serde_json::Value> {
        within(PHASE, "the session outcome", async {
            loop {
                let response = context
                    .client
                    .get(context.base_url.join(location)?)
                    .send()
                    .await?;
                if response.status() == StatusCode::OK {
                    let manifest = response.json::<serde_json::Value>().await?;
                    if !manifest["outcome"].is_null() {
                        return Ok::<_, anyhow::Error>(manifest);
                    }
                }
                tokio::time::sleep(DURABLE_READ_POLL).await;
            }
        })
        .await?
    }

    #[test]
    #[timeout("8 minutes")]
    async fn durable_streams_create_retry_after_executor_kill_returns_the_same_invocation(
        matrix: &Matrix,
    ) -> anyhow::Result<()> {
        let deps = &matrix.deps;
        for fixture in durable_fixtures() {
            let context = durable_context(deps, fixture).await?;
            let run = next_run();
            let session = uuid::Uuid::new_v4();
            let location = format!(
                "/fault-matrix/{session}/numbered/{run}/{COUNT}/invocations/{session}?delay_ms={PRODUCER_DELAY_MS}"
            );
            let first = create_session(&context, &location, StatusCode::CREATED).await?;
            let before = kill_executors(deps).await?;
            let effect = restart_executors(deps, before).await?;
            let retried = within(PHASE, "the creating retry", async {
                loop {
                    match create_session(&context, &location, StatusCode::OK).await {
                        Ok(id) => return id,
                        Err(error) => {
                            tracing::info!("the creating retry failed: {error}");
                            tokio::time::sleep(DURABLE_READ_POLL).await;
                        }
                    }
                }
            })
            .await?;
            effect.ensure_happened()?;
            ensure!(
                retried == first,
                "{}: the retry started invocation {retried}, not {first}",
                fixture.sdk
            );
        }
        Ok(())
    }

    #[test]
    #[timeout("8 minutes")]
    async fn durable_streams_ended_session_keeps_its_manifest_after_executor_kill(
        matrix: &Matrix,
    ) -> anyhow::Result<()> {
        let deps = &matrix.deps;
        for fixture in durable_fixtures() {
            let context = durable_context(deps, fixture).await?;
            let run = next_run();
            let session = uuid::Uuid::new_v4();
            let location = format!("/fault-matrix/{session}/failing/{run}/2/invocations/{session}");
            create_session(&context, &location, StatusCode::CREATED).await?;
            let ended = ended_manifest(&context, &location).await?;
            ensure!(
                ended["streams"][0]["terminal"]["kind"] == "failed",
                "{}: the failed slot shows {ended}",
                fixture.sdk
            );
            let before = kill_executors(deps).await?;
            let effect = restart_executors(deps, before).await?;
            let reopened = ended_manifest(&context, &location).await?;
            effect.ensure_happened()?;
            ensure!(
                reopened == ended,
                "{}: the manifest changed from {ended} to {reopened}",
                fixture.sdk
            );
        }
        Ok(())
    }

    /// The status and body of a request, once the cluster answers it after a fault.
    async fn answered(
        context: &HttpTestContext,
        method: reqwest::Method,
        location: &str,
    ) -> anyhow::Result<(StatusCode, bytes::Bytes)> {
        within(PHASE, "the answer after the fault", async {
            loop {
                let sent = context
                    .client
                    .request(method.clone(), context.base_url.join(location)?)
                    .send()
                    .await;
                match sent {
                    Ok(response) if !response.status().is_server_error() => {
                        return Ok::<_, anyhow::Error>((
                            response.status(),
                            response.bytes().await?,
                        ));
                    }
                    other => {
                        tracing::info!("the request was not answered: {other:?}");
                        tokio::time::sleep(DURABLE_READ_POLL).await;
                    }
                }
            }
        })
        .await?
    }

    #[test]
    #[timeout("8 minutes")]
    async fn durable_streams_expired_session_id_is_not_reused_after_executor_kill(
        matrix: &Matrix,
    ) -> anyhow::Result<()> {
        let deps = &matrix.deps;
        for fixture in durable_fixtures() {
            let context = durable_context(deps, fixture).await?;
            let run = next_run();
            let session = uuid::Uuid::new_v4();
            let location = format!(
                "/fault-matrix/{session}/numbered/{run}/{COUNT}/invocations/{session}?delay_ms={PRODUCER_DELAY_MS}"
            );
            let created = context
                .client
                .put(context.base_url.join(&location)?)
                .header("stream-ttl", "0")
                .send()
                .await?;
            ensure!(
                created.status() == StatusCode::CREATED,
                "{}: session create returned {}",
                fixture.sdk,
                created.status()
            );
            let expired = answered(&context, reqwest::Method::PUT, &location).await?;
            ensure!(
                expired.0 == StatusCode::CONFLICT,
                "{}: a create of an expired session returned {}",
                fixture.sdk,
                expired.0
            );
            let before = kill_executors(deps).await?;
            let effect = restart_executors(deps, before).await?;
            let reopened = answered(&context, reqwest::Method::PUT, &location).await?;
            effect.ensure_happened()?;
            ensure!(
                reopened == expired,
                "{}: the answer changed from {expired:?} to {reopened:?}",
                fixture.sdk
            );
        }
        Ok(())
    }

    #[test]
    #[timeout("8 minutes")]
    async fn durable_streams_deleted_slot_stays_deleted_after_executor_kill(
        matrix: &Matrix,
    ) -> anyhow::Result<()> {
        let deps = &matrix.deps;
        for fixture in durable_fixtures() {
            let context = durable_context(deps, fixture).await?;
            let run = next_run();
            let mut read = open_durable_stream(&context, run, PRODUCER_DELAY_MS).await?;
            // A slot can be deleted once the invocation has started.
            read.read_until(&context, |read| read.records.len() >= PAUSE_AFTER as usize)
                .await?;
            let deleted = answered(&context, reqwest::Method::DELETE, &read.path).await?;
            ensure!(
                deleted.0 == StatusCode::NO_CONTENT,
                "{}: the slot delete returned {}",
                fixture.sdk,
                deleted.0
            );
            let before = kill_executors(deps).await?;
            let effect = restart_executors(deps, before).await?;
            for (method, expected) in [
                (reqwest::Method::GET, StatusCode::GONE),
                (reqwest::Method::PUT, StatusCode::CONFLICT),
            ] {
                let (status, _) = answered(&context, method.clone(), &read.path).await?;
                ensure!(
                    status == expected,
                    "{}: {method} on the deleted slot returned {status}, not {expected}",
                    fixture.sdk
                );
            }
            effect.ensure_happened()?;
        }
        Ok(())
    }

    #[test]
    #[timeout("8 minutes")]
    async fn durable_streams_read_survives_worker_service_restart(
        matrix: &Matrix,
    ) -> anyhow::Result<()> {
        let deps = &matrix.deps;
        let service = Arc::new(RestartableWorkerService::start(deps).await?);
        let view = deps.with_worker_service(service.clone());
        for fixture in durable_fixtures() {
            let context = durable_context(&view, fixture).await?;
            let run = next_run();
            let mut read = open_durable_stream(&context, run, PRODUCER_DELAY_MS).await?;
            read.read_until(&context, |read| read.records.len() >= PAUSE_AFTER as usize)
                .await?;
            ensure!(!read.closed, "the stream closed before the fault");
            let before = service.pid().context("the service is not running")?;
            service.restart().await;
            let after = service.pid().context("the service did not restart")?;
            // The client resumes from its offset on the restarted gateway.
            read.read_until(&context, |read| read.closed).await?;
            InjectorEffect::WorkerServiceRestarted { before, after }.ensure_happened()?;
            assert_resumed(run, COUNT, &read.delivery()).with_context(|| {
                format!("{}: Durable Streams worker-service restart", fixture.sdk)
            })?;
        }
        Ok(())
    }

    #[test]
    #[timeout("8 minutes")]
    async fn durable_streams_long_poll_survives_client_drop(matrix: &Matrix) -> anyhow::Result<()> {
        let deps = &matrix.deps;
        let relayed = Arc::new(RelayedWorkerService::start(deps.worker_service()).await?);
        let view = deps.with_worker_service(relayed.clone());
        for fixture in durable_fixtures() {
            let context = durable_context(&view, fixture).await?;
            let run = next_run();
            let mut read = open_durable_stream(&context, run, LONG_POLL_PRODUCER_DELAY_MS).await?;
            read.read_until(&context, |read| read.records.len() >= PAUSE_AFTER as usize)
                .await?;
            ensure!(!read.closed, "the stream closed before the fault");
            // The relay drops a long-poll that waits at the tail, and that long-poll fails.
            // A long-poll that a new record answers first is a lost race: its records are kept
            // and the drop is tried again at the new tail.
            let resets = loop {
                ensure!(
                    !read.closed,
                    "every long-poll was answered before the relay could drop it"
                );
                let url = read.url(&context, true)?;
                let pending = tokio::spawn(context.client.get(url).send());
                tokio::time::sleep(LONG_POLL_SETTLE).await;
                if pending.is_finished() {
                    read.apply(DurablePage::receive(pending.await??).await?)?;
                    continue;
                }
                let resets = relayed.drop_connections().await;
                let received = match pending.await? {
                    Ok(response) => DurablePage::receive(response).await,
                    Err(error) => Err(error),
                };
                match received {
                    Ok(page) => read.apply(page)?,
                    Err(error) => {
                        tracing::info!("the dropped long-poll failed: {error}");
                        break resets;
                    }
                }
            };
            InjectorEffect::ClientDropped { resets }.ensure_happened()?;
            // Reconnect with the saved offset and long-poll to the end.
            within(PHASE, "the long-poll read to the end", async {
                while !read.closed {
                    read.read(&context, true).await?;
                }
                Ok::<_, anyhow::Error>(())
            })
            .await??;
            assert_resumed(run, COUNT, &read.delivery()).with_context(|| {
                format!("{}: Durable Streams long-poll client drop", fixture.sdk)
            })?;
        }
        Ok(())
    }
}
