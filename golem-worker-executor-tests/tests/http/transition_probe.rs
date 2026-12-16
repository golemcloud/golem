use super::*;
use axum::routing::any;
use golem_common::model::agent::{RevertToOplogIndex, RevertWorkerTarget};
use golem_test_framework::dsl::{SETTLE_TIMEOUT, within};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor_test_utils::ReplayAdmissionStage as Stage;
use golem_worker_executor_test_utils::Teardown;
use pretty_assertions::assert_eq;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use test_r::test;
use tokio::sync::{mpsc, oneshot};

/// How long the test waits for an invocation together with the gate coordination that drives it.
const COORDINATED_CALL_TIMEOUT: Duration = Duration::from_secs(40);

/// The function name of the P3 monotonic clock `Start`.
const CLOCK_NOW: &str = "clocks::monotonic-clock::now";
const TRAILERS_WRITE: &str = "http::types::request::trailers-write";

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("http_tests")]
    PrecompiledComponent
);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecoverySchedule {
    ClockClaimFirst,
    SendClaimFirst,
    ClockIssuedBeforeSend,
    RetainedControl,
}

async fn http_clock_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    component: &PrecompiledComponent,
    schedule: RecoverySchedule,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let (tx, mut requests) = mpsc::unbounded_channel();
    let count = Arc::new(AtomicUsize::new(0));
    let route = {
        let count = count.clone();
        Router::new().route(
            "/transition",
            any(move || {
                let tx = tx.clone();
                let count = count.clone();
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    let (release, wait) = oneshot::channel();
                    tx.send(release).unwrap();
                    let _ = wait.await;
                    http::StatusCode::NO_CONTENT
                }
            }),
        )
    };
    let server = LocalHttpServer::serve(route).await?;
    let HttpClient {
        component,
        agent_id: agent,
        worker_id: worker,
    } = start_http_client(&executor, &context, component, "HttpClient4", server.env()).await?;
    let mut before_clock = executor.gate_next_replay_access_admission(
        &worker.agent_id,
        "monotonic-clock::now",
        Stage::BeforeDeferredStart,
    );
    let mut issued_clock = executor.gate_next_replay_access_admission(
        &worker.agent_id,
        "monotonic-clock::now",
        Stage::AfterDeferredStart,
    );
    // The replay schedules pause send before it can drive the trailers writer. Keep
    // that writer's Start and acknowledgement after the cut at the clock Start.
    let mut trailers_write = executor.gate_next_replay_access_admission(
        &worker.agent_id,
        TRAILERS_WRITE,
        Stage::BeforeLiveStart,
    );
    let recording = executor.invoke_and_await_agent(
        &component,
        &agent,
        "transition_clock_probe",
        data_value!(schedule != RecoverySchedule::RetainedControl),
    );
    let coordinate = async {
        before_clock.entered().await;
        let release_http = requests.recv().await.expect("HTTP recording starts");
        before_clock.release();
        issued_clock.entered().await;
        executor.commit_oplog(&worker.agent_id).await?;
        trailers_write.entered().await;
        trailers_write.release();
        issued_clock.release();
        release_http.send(()).unwrap();
        anyhow::Ok(())
    };
    let (recorded, coordinated) = within(
        COORDINATED_CALL_TIMEOUT,
        "the recording invocation and its gate coordination",
        async { tokio::join!(recording, coordinate) },
    )
    .await?;
    coordinated?;
    assert_eq!(recorded?.into_typed::<u16>()?, 204);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let clock = entries
        .first_index_of(
            |entry| matches!(entry, PublicOplogEntry::Start(start) if start.function_name == CLOCK_NOW),
        )
        .expect("recorded P3 clock Start");
    let trailers = entries
        .starts_of(TRAILERS_WRITE)
        .first()
        .expect("recorded request trailers write")
        .oplog_index;
    assert!(clock < trailers, "the cut must exclude the trailers write");
    executor
        .revert(
            &worker,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: clock,
            }),
        )
        .await?;
    drop(before_clock);
    drop(issued_clock);

    let executor = executor.restart(Teardown::Drop).await?;
    let mut before_clock = executor.gate_next_replay_access_admission(
        &worker.agent_id,
        "monotonic-clock::now",
        Stage::BeforeDeferredStart,
    );
    let mut issued_clock = executor.gate_next_replay_access_admission(
        &worker.agent_id,
        "monotonic-clock::now",
        Stage::AfterDeferredStart,
    );
    let mut before_send = executor.gate_next_replay_access_admission(
        &worker.agent_id,
        "client::send",
        Stage::AfterScope,
    );
    let mut issued_send = executor.gate_next_replay_access_admission(
        &worker.agent_id,
        "client::send",
        Stage::AfterStart,
    );
    let mut before_scope = (schedule == RecoverySchedule::ClockIssuedBeforeSend).then(|| {
        executor.gate_next_replay_access_admission(
            &worker.agent_id,
            "client::send",
            Stage::BeforeScope,
        )
    });
    let reconstruction =
        executor.invoke_and_await_agent(&component, &agent, "stored_send_error", data_value!());
    let coordinate = async {
        before_clock.entered().await;
        if let Some(before_scope) = &mut before_scope {
            before_scope.entered().await;
            before_clock.release();
            issued_clock.entered().await;
            before_scope.release();
        }
        before_send.entered().await;
        if schedule == RecoverySchedule::ClockClaimFirst {
            before_clock.release();
            issued_clock.entered().await;
        }
        before_send.release();
        issued_send.entered().await;
        if matches!(
            schedule,
            RecoverySchedule::SendClaimFirst | RecoverySchedule::RetainedControl
        ) {
            before_clock.release();
            issued_clock.entered().await;
        }
        issued_send.release();
        issued_clock.release();
        let release = requests.recv().await.expect("HTTP recovery starts");
        release.send(()).unwrap();
        anyhow::Ok(())
    };
    let (recovered, coordinated) = within(
        COORDINATED_CALL_TIMEOUT,
        "the reconstructing invocation and its gate coordination",
        async { tokio::join!(reconstruction, coordinate) },
    )
    .await?;
    coordinated?;
    assert_eq!(recovered?.into_typed::<String>()?, "none");
    assert_eq!(count.load(Ordering::SeqCst), 2);
    executor.commit_oplog(&worker.agent_id).await?;
    let repaired = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let dropped_regions: Vec<_> = repaired
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Revert(params) => Some(params.dropped_region.clone()),
            _ => None,
        })
        .collect();
    let repaired: Vec<_> = repaired
        .into_iter()
        .filter(|entry| {
            !dropped_regions
                .iter()
                .any(|region| region.contains(entry.oplog_index))
        })
        .collect();
    OplogRules::of(&repaired)
        .ended_calls("http::client::send", 1)
        .check();
    let sends = partition_starts(&repaired, "http::client::send");
    assert_eq!(
        sends.ended,
        partition_starts(&entries, "http::client::send").ended,
        "recovery completes the original send Start in place"
    );
    let retained_clock = repaired.first_index_of(
        |entry| matches!(entry, PublicOplogEntry::Start(start) if start.function_name == CLOCK_NOW),
    );
    drop(before_clock);
    drop(issued_clock);
    drop(before_send);
    drop(issued_send);
    drop(before_scope);

    let executor = executor.restart(Teardown::Drop).await?;
    let before = count.load(Ordering::SeqCst);
    let second = within(
        SETTLE_TIMEOUT,
        "the replayed stored_send_error invocation",
        executor.invoke_and_await_agent(&component, &agent, "stored_send_error", data_value!()),
    )
    .await;
    drop(server);
    let retained_clock = retained_clock.expect("a replayable clock Start survives recovery");
    assert_eq!(retained_clock, clock, "recovery adopts the old clock Start");
    // The adopted clock call keeps its End and has no completion marker.
    let retained_clock_call = repaired.call(retained_clock);
    assert!(!retained_clock_call.ends.is_empty());
    assert!(retained_clock_call.deliveries.is_empty() && retained_clock_call.discards.is_empty());
    assert_eq!(second??.into_typed::<String>()?, "none");
    assert_eq!(
        before,
        count.load(Ordering::SeqCst),
        "completed replay must not repeat HTTP"
    );
    Ok(())
}

#[test]
#[test_r::timeout("3m")]
async fn http_clock_claim_before_send_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    http_clock_recovery(
        last_unique_id,
        deps,
        component,
        RecoverySchedule::ClockClaimFirst,
    )
    .await
}

#[test]
#[test_r::timeout("3m")]
async fn http_clock_send_recovery_before_claim(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    http_clock_recovery(
        last_unique_id,
        deps,
        component,
        RecoverySchedule::SendClaimFirst,
    )
    .await
}

#[test]
#[test_r::timeout("3m")]
async fn http_clock_issued_before_send_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    http_clock_recovery(
        last_unique_id,
        deps,
        component,
        RecoverySchedule::ClockIssuedBeforeSend,
    )
    .await
}

#[test]
#[test_r::timeout("3m")]
async fn http_clock_retained_start_without_jump(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    http_clock_recovery(
        last_unique_id,
        deps,
        component,
        RecoverySchedule::RetainedControl,
    )
    .await
}
