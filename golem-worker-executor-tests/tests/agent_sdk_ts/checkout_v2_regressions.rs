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

use crate::Tracing;
use axum::Router;
use axum::routing::post;
use golem_common::model::oplog::{OplogIndex, PublicOplogEntry};
use golem_common::model::{AgentStatus, IdempotencyKey};
use golem_common::schema::TypedSchemaValue;
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::{SETTLE_TIMEOUT, TestDsl, poll_until, within};
use golem_test_framework::local_http::LocalHttpServer;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides,
    WorkerExecutorTestDependencies, start_with_overrides,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::oneshot;
use tracing::Instrument;

use super::manifest_http_5xx_retry_policy;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_sdk_ts")]
    PrecompiledComponent
);

/// How long scenario 1 keeps `/payment/charge` failing before it resets the chaos.
const PAYMENT_FAILURE_WINDOW: Duration = Duration::from_secs(5);

/// How often scenario 2 reads the shipment attempt counter.
const SHIPMENT_ATTEMPT_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// How long scenario 3 waits for the agent to settle after the crash.
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(60);

// ===========================================================================
// CheckoutAgentV2 / chaos-backend reproducers
//
// The four tests below mirror the four shell scripts in the user's
// `~/projects/craft/golem/scripts/` directory:
//
//   s1-payment-failure.sh   → ts_v2_s1_payment_failure_then_reset
//   s2-shipment-hang.sh     → ts_v2_s2_shipment_hangs_then_reset
//   s3-process-crash.sh     → ts_v2_s3_process_crash_mid_workflow
//   s4-high-chaos.sh        → ts_v2_s4_sustained_70_percent_chaos
//
// They share:
//   - a `CheckoutAgentV2` agent that does four sequential POSTs
//     (`/inventory/reserve`, `/payment/charge`, `/shipment/create`,
//     `/email/send`) with 10s `AbortController` deadlines and JSON bodies,
//   - a Rust port of `chaos-backend/server.ts` (the same four routes plus
//     per-endpoint `failureRate`/`latencyMs`/`hang` chaos config that the
//     test harness can mutate at runtime), and
//   - a manifest `http-5xx-retry` policy keyed on `status-code in
//     {500,502,503,504}` matching the user's `golem.yaml`
//     `retryPolicyDefaults`.
// ===========================================================================

#[derive(Clone, Default)]
struct EndpointChaos {
    failure_rate: f64,
    latency_ms: u64,
    hang: bool,
}

#[derive(Clone, Copy)]
enum Endpoint {
    Inventory,
    Payment,
    Shipment,
    Email,
}

/// Per-endpoint *request-arrival* counters. Bumped at the very top of
/// each business handler — BEFORE chaos is applied — so they include
/// hung, failed, and successful requests alike. Used to detect the
/// tight replay/retry loops the user observed (where the chaos log
/// fills with thousands of hits even though the agent never makes
/// durable progress).
#[derive(Default)]
struct AttemptCounts {
    inventory: AtomicUsize,
    payment: AtomicUsize,
    shipment: AtomicUsize,
    email: AtomicUsize,
}

/// One count per endpoint of the chaos-backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EndpointCounts {
    inventory: usize,
    payment: usize,
    shipment: usize,
    email: usize,
}

impl EndpointCounts {
    const fn new(inventory: usize, payment: usize, shipment: usize, email: usize) -> Self {
        Self {
            inventory,
            payment,
            shipment,
            email,
        }
    }
}

#[derive(Default)]
struct ChaosState {
    inventory: EndpointChaos,
    payment: EndpointChaos,
    shipment: EndpointChaos,
    email: EndpointChaos,
}

/// Per-endpoint count of applied effects (chaos-passed, body-consumed
/// calls), mirroring the original node.js chaos-backend's
/// `log[name]` length used by the tests' assertions.
#[derive(Default)]
struct LogState {
    inventory: usize,
    payment: usize,
    shipment: usize,
    email: usize,
}

/// Inner shared state of the embedded chaos-backend. Cloned into both
/// the test-facing `ChaosBackend` handle and the axum router so config
/// mutations are visible to in-flight handler invocations.
#[derive(Clone)]
struct ChaosInner {
    attempts: Arc<AttemptCounts>,
    chaos: Arc<Mutex<ChaosState>>,
    log: Arc<Mutex<LogState>>,
    email_response_gate: Arc<Mutex<Option<EmailResponseGate>>>,
}

struct EmailResponseGate {
    arrived: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

impl ChaosInner {
    fn read_chaos(&self, ep: Endpoint) -> EndpointChaos {
        let g = self.chaos.lock().unwrap();
        match ep {
            Endpoint::Inventory => g.inventory.clone(),
            Endpoint::Payment => g.payment.clone(),
            Endpoint::Shipment => g.shipment.clone(),
            Endpoint::Email => g.email.clone(),
        }
    }

    fn bump_attempt(&self, ep: Endpoint) {
        let counter = match ep {
            Endpoint::Inventory => &self.attempts.inventory,
            Endpoint::Payment => &self.attempts.payment,
            Endpoint::Shipment => &self.attempts.shipment,
            Endpoint::Email => &self.attempts.email,
        };
        counter.fetch_add(1, Ordering::SeqCst);
    }

    fn bump_log(&self, ep: Endpoint) {
        let mut g = self.log.lock().unwrap();
        let slot = match ep {
            Endpoint::Inventory => &mut g.inventory,
            Endpoint::Payment => &mut g.payment,
            Endpoint::Shipment => &mut g.shipment,
            Endpoint::Email => &mut g.email,
        };
        *slot += 1;
    }
}

/// The held response of the next email request: `arrived` fires once the peer has applied the
/// effect, and sending on `release` lets the response go out.
struct HeldEmailResponse {
    arrived: oneshot::Receiver<()>,
    release: oneshot::Sender<()>,
}

/// Embedded in-process chaos-backend handle returned by
/// `start_chaos_backend`. Holds:
///   - shared chaos config that handlers consult on every request,
///   - per-endpoint attempt counters,
///   - per-endpoint successful-call counters,
///   - an `Arc<LocalHttpServer>` that stops the axum server when the
///     last `ChaosBackend` clone is dropped (matching the kill-on-drop
///     semantics of the previous `tokio::process::Child` handle).
#[derive(Clone)]
struct ChaosBackend {
    port: u16,
    inner: ChaosInner,
    _shutdown: Arc<LocalHttpServer>,
}

impl ChaosBackend {
    /// Withhold the next email response after applying its effect. Later
    /// requests remain ungated, including recovery of the ambiguous HTTP call.
    fn hold_email_response(&self) -> HeldEmailResponse {
        let (arrived_tx, arrived_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        *self.inner.email_response_gate.lock().unwrap() = Some(EmailResponseGate {
            arrived: arrived_tx,
            release: release_rx,
        });
        HeldEmailResponse {
            arrived: arrived_rx,
            release: release_tx,
        }
    }

    fn attempts_snapshot(&self) -> EndpointCounts {
        let a = &self.inner.attempts;
        EndpointCounts::new(
            a.inventory.load(Ordering::SeqCst),
            a.payment.load(Ordering::SeqCst),
            a.shipment.load(Ordering::SeqCst),
            a.email.load(Ordering::SeqCst),
        )
    }

    fn set(&self, ep: Endpoint, c: EndpointChaos) {
        let mut g = self.inner.chaos.lock().unwrap();
        match ep {
            Endpoint::Inventory => g.inventory = c,
            Endpoint::Payment => g.payment = c,
            Endpoint::Shipment => g.shipment = c,
            Endpoint::Email => g.email = c,
        }
    }

    async fn set_inventory(&self, c: EndpointChaos) {
        self.set(Endpoint::Inventory, c);
    }
    async fn set_payment(&self, c: EndpointChaos) {
        self.set(Endpoint::Payment, c);
    }
    async fn set_shipment(&self, c: EndpointChaos) {
        self.set(Endpoint::Shipment, c);
    }
    async fn set_email(&self, c: EndpointChaos) {
        self.set(Endpoint::Email, c);
    }

    /// Mirrors the node.js `/_chaos/reset` route: clears all chaos
    /// config across every endpoint. Like the original it does NOT clear
    /// the `log` counters — successful-call counts accumulate for the
    /// life of the backend.
    async fn reset(&self) {
        *self.inner.chaos.lock().unwrap() = ChaosState::default();
    }

    /// Returns the per-endpoint applied-effect
    /// counts as observed by the chaos-backend (chaos-passed, body
    /// consumed, response possibly withheld). For total wire-level attempt counts
    /// (including hung/failed requests) use `attempts_snapshot`.
    async fn snapshot(&self) -> EndpointCounts {
        let g = self.inner.log.lock().unwrap();
        EndpointCounts::new(g.inventory, g.payment, g.shipment, g.email)
    }
}

fn rand_id8() -> String {
    format!("{:08x}", rand::random::<u32>())
}

/// Per-endpoint business handler. Mirrors the node.js chaos-backend's
/// `applyChaos` semantics exactly:
///   - bump the wire-level attempt counter first (matches the previous
///     TCP-relay sniffing that incremented before the request reached
///     the server),
///   - apply latency,
///   - if `hang`, never respond and never consume the request body,
///   - if a synthetic failure fires, return 500 *without* consuming the
///     request body (matches the node.js `send(res, 500, ...); return false`
///     wire shape that the previous TCP relay was preserving),
///   - otherwise read the body, bump the success counter, return a 200
///     response shaped like the original handler.
async fn business_handler(
    state: ChaosInner,
    ep: Endpoint,
    req: axum::http::Request<axum::body::Body>,
) -> axum::response::Response {
    state.bump_attempt(ep);

    let cfg = state.read_chaos(ep);

    if cfg.latency_ms > 0 {
        tokio::time::sleep(Duration::from_millis(cfg.latency_ms)).await;
    }

    if cfg.hang {
        // Never respond — mirrors node.js handler returning false from
        // `applyChaos` and not calling `res.end()`.
        std::future::pending::<()>().await;
        unreachable!();
    }

    if cfg.failure_rate > 0.0 && rand::random::<f64>() < cfg.failure_rate {
        return chaos_failure_response();
    }

    let body_bytes = match axum::body::to_bytes(req.into_body(), usize::MAX).await {
        Ok(b) => b,
        Err(_) => return chaos_failure_response(),
    };
    let body_json: serde_json::Value = serde_json::from_slice(&body_bytes)
        .unwrap_or(serde_json::Value::Object(Default::default()));

    state.bump_log(ep);

    let order_id = body_json
        .get("orderId")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let id = rand_id8();
    let resp_body = match ep {
        Endpoint::Inventory => serde_json::json!({
            "reservationId": format!("res_{id}"),
            "orderId": order_id,
        }),
        Endpoint::Payment => {
            let amount = body_json
                .get("amount")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let currency = body_json
                .get("currency")
                .cloned()
                .unwrap_or_else(|| serde_json::Value::String("USD".to_string()));
            serde_json::json!({
                "paymentId": format!("pay_{id}"),
                "orderId": order_id,
                "amount": amount,
                "currency": currency,
            })
        }
        Endpoint::Shipment => {
            let tracking = format!(
                "1Z{:012X}",
                rand::random::<u64>() & 0x0000_FFFF_FFFF_FFFFu64
            );
            serde_json::json!({
                "shipmentId": format!("shp_{id}"),
                "trackingNumber": tracking,
                "orderId": order_id,
            })
        }
        Endpoint::Email => {
            let to = body_json
                .get("to")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            serde_json::json!({
                "messageId": format!("msg_{id}"),
                "to": to,
            })
        }
    };

    if matches!(ep, Endpoint::Email) {
        let gate = state.email_response_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            let _ = gate.arrived.send(());
            let _ = gate.release.await;
        }
    }

    axum::response::Response::builder()
        .status(200)
        .header("content-type", "application/json")
        .body(axum::body::Body::from(resp_body.to_string()))
        .unwrap()
}

fn chaos_failure_response() -> axum::response::Response {
    axum::response::Response::builder()
        .status(500)
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            r#"{"error":"chaos: synthetic failure"}"#,
        ))
        .unwrap()
}

/// Spawn an embedded in-process axum chaos-backend on an ephemeral port.
///
/// The caller hands the backend's `port` to the agent
/// under test (so it talks to a real HTTP server at the wire level) and
/// uses the `ChaosBackend` handle to mutate chaos config (`set_*` /
/// `reset`) and read counts (`snapshot` / `attempts_snapshot`). The
/// embedded server is aborted when the last `ChaosBackend` clone is
/// dropped, mirroring the kill-on-drop semantics of the previous
/// `npx tsx server.ts` child process.
async fn start_chaos_backend() -> ChaosBackend {
    let inner = ChaosInner {
        attempts: Arc::new(AttemptCounts::default()),
        chaos: Arc::new(Mutex::new(ChaosState::default())),
        log: Arc::new(Mutex::new(LogState::default())),
        email_response_gate: Arc::new(Mutex::new(None)),
    };

    let make_route = |ep: Endpoint| {
        let s = inner.clone();
        move |req: axum::http::Request<axum::body::Body>| {
            let s = s.clone();
            async move { business_handler(s, ep, req).await }
        }
    };

    let app = Router::new()
        .route("/inventory/reserve", post(make_route(Endpoint::Inventory)))
        .route("/payment/charge", post(make_route(Endpoint::Payment)))
        .route("/shipment/create", post(make_route(Endpoint::Shipment)))
        .route("/email/send", post(make_route(Endpoint::Email)));

    let http_server = LocalHttpServer::serve(app).await.unwrap();
    let port = http_server.port();

    tracing::info!(port, "embedded chaos-backend ready");

    ChaosBackend {
        port,
        inner,
        _shutdown: Arc::new(http_server),
    }
}

/// Common executor overrides for the four V2 scenarios:
/// `manifest-5xx-retry` policy with a 2s periodic delay (matching the
/// user's `golem.yaml`), `max_retries: 10000` (also matching the user's
/// `countBox` budget). Worker-level trap retry is left at its default
/// because the user did not customize it.
fn v2_overrides() -> TestExecutorOverrides {
    TestExecutorOverrides {
        retry_policies: Some(vec![manifest_http_5xx_retry_policy(
            "manifest-5xx-retry",
            // Matches the `periodic: "2s"` in the user's `golem.yaml`
            // `retryPolicyDefaults.local.http-5xx-retry`.
            Duration::from_secs(2),
        )]),
        ..Default::default()
    }
}

/// Args for `CheckoutAgentV2.checkout(host, port, customerEmail, amount,
/// address, sku, qty)`. Centralized so the four tests stay in lockstep.
fn checkout_args(host: &str, port: u16) -> TypedSchemaValue {
    data_value!(
        host,
        port as f64,
        "alice@example.com",
        42.0_f64,
        "1 Main St",
        "sku-1",
        1.0_f64,
    )
}

/// ---------------------------------------------------------------------------
/// Scenario 1 — 100% payment failure (then chaos reset).
///
/// Mirrors `~/projects/craft/golem/scripts/s1-payment-failure.sh`:
///   1. Set `/payment/charge` `failureRate = 1.0`.
///   2. Trigger `CheckoutAgentV2.checkout` (fire-and-forget).
///   3. Hold the failure for 5 seconds, then reset chaos.
///   4. Wait for the agent to reach `Idle`.
///   5. Assert each endpoint succeeded exactly once (final counts =
///      inventory=1, payment=1, shipment=1, email=1).
///
/// What the user observes: V2 fails on the first /payment/charge POST,
/// the host inline status-code retry only fires once, the next 500 escapes
/// to the guest which throws, the default trap-retry exhausts (3 attempts)
/// and the agent goes to `Failed` with payment=0.
/// ---------------------------------------------------------------------------
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn ts_v2_s1_payment_failure_then_reset(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_ts")] agent_sdk_ts: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, v2_overrides()).await?;

    let backend = start_chaos_backend().await;

    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_ts)
        .store()
        .await?;

    let agent_id = agent_key!("CheckoutAgentV2", "ord-s1-v2");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), HashMap::new(), Vec::new())
        .await?;

    // 1. Configure 100% payment failure.
    backend
        .set_payment(EndpointChaos {
            failure_rate: 1.0,
            ..Default::default()
        })
        .await;

    // 2. Spawn the chaos reset on a background task so the invocation runs
    //    concurrently with the chaos manipulation, exactly like the shell
    //    script's fire-and-forget invoke + sleep + reset sequence.
    let backend_for_reset = backend.clone();
    let reset_handle = tokio::spawn(
        async move {
            tokio::time::sleep(PAYMENT_FAILURE_WINDOW).await;
            tracing::info!("S1: 5s elapsed, resetting chaos so /payment recovers");
            backend_for_reset.reset().await;
        }
        .in_current_span(),
    );

    // 3. Trigger the checkout (we use invoke-and-await rather than
    //    fire-and-forget+poll because both end states are equivalent here:
    //    the user's polling loop just waits for the workflow to finish).
    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "checkout",
            checkout_args("127.0.0.1", backend.port),
        )
        .await?
        .into_typed::<bool>()?;

    let _ = reset_handle.await;

    let EndpointCounts {
        inventory: inv,
        payment: pay,
        shipment: ship,
        email: mail,
    } = backend.snapshot().await;
    eprintln!("S1 final counts: inventory={inv} payment={pay} shipment={ship} email={mail}");

    assert!(
        result,
        "S1: agent must complete successfully once /payment recovers"
    );
    assert_eq!(
        inv, 1,
        "S1: inventory must succeed exactly once, observed {inv}"
    );
    assert_eq!(
        pay, 1,
        "S1: payment must succeed exactly once, observed {pay}"
    );
    assert_eq!(
        ship, 1,
        "S1: shipment must succeed exactly once, observed {ship}"
    );
    assert_eq!(
        mail, 1,
        "S1: email must succeed exactly once, observed {mail}"
    );

    let _ = worker_id;
    Ok(())
}

/// ---------------------------------------------------------------------------
/// Scenario 2 — `/shipment` hangs forever, then chaos reset.
///
/// Mirrors `~/projects/craft/golem/scripts/s2-shipment-hang.sh`:
///   1. Set `/shipment/create` `hang = true`.
///   2. Trigger `CheckoutAgentV2.checkout`.
///   3. Wait 15 seconds — long enough for the agent's 10s
///      `AbortController` deadline to fire at least once.
///   4. Reset chaos so subsequent `/shipment` calls succeed.
///   5. Wait for the agent to reach `Idle`.
///   6. Assert each endpoint succeeded exactly once and that the live
///      `/shipment` request count is bounded — the user observed
///      thousands of in-flight shipment calls in a tight replay loop.
/// ---------------------------------------------------------------------------
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn ts_v2_s2_shipment_hangs_then_reset(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_ts")] agent_sdk_ts: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, v2_overrides()).await?;

    let backend = start_chaos_backend().await;

    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_ts)
        .store()
        .await?;

    let agent_id = agent_key!("CheckoutAgentV2", "ord-s2-v2");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), HashMap::new(), Vec::new())
        .await?;

    backend
        .set_shipment(EndpointChaos {
            hang: true,
            ..Default::default()
        })
        .await;

    let backend_for_reset = backend.clone();
    let reset_handle = tokio::spawn(
        async move {
            poll_until(
                SETTLE_TIMEOUT,
                SHIPMENT_ATTEMPT_POLL_INTERVAL,
                "a second shipment attempt",
                || async {
                    let shipment = backend_for_reset.attempts_snapshot().shipment;
                    Ok(if shipment < 2 {
                        Err(format!("{shipment} shipment attempts"))
                    } else {
                        Ok(())
                    })
                },
            )
            .await?;
            backend_for_reset.reset().await;
            Ok::<(), anyhow::Error>(())
        }
        .in_current_span(),
    );

    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "checkout",
            checkout_args("127.0.0.1", backend.port),
        )
        .await?
        .into_typed::<bool>()?;

    reset_handle.await??;

    let EndpointCounts {
        inventory: inv,
        payment: pay,
        shipment: ship,
        email: mail,
    } = backend.snapshot().await;
    let EndpointCounts {
        inventory: inv_a,
        payment: pay_a,
        shipment: ship_a,
        email: mail_a,
    } = backend.attempts_snapshot();
    eprintln!(
        "S2 final counts: inventory={inv} payment={pay} shipment={ship} email={mail}; \
         attempts: inventory={inv_a} payment={pay_a} shipment={ship_a} email={mail_a}"
    );

    assert!(
        result,
        "S2: agent must complete successfully once /shipment recovers"
    );
    assert_eq!(
        inv, 1,
        "S2: inventory must succeed exactly once, observed {inv}"
    );
    assert_eq!(
        pay, 1,
        "S2: payment must succeed exactly once, observed {pay}"
    );
    assert_eq!(
        ship, 1,
        "S2: shipment must succeed exactly once, observed {ship}"
    );
    assert_eq!(
        mail, 1,
        "S2: email must succeed exactly once, observed {mail}"
    );

    // The guest cancels each timed-out request and appends a fresh send. Cancellation
    // is not a transient host error and must not consume the host retry budget.
    assert!(
        (2..=11).contains(&ship_a),
        "S2: shipment must retry after cancellation, within the guest's eleven-attempt bound; observed {ship_a}"
    );

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let start_indices: HashSet<_> = oplog
        .iter()
        .filter_map(|e| match &e.entry {
            PublicOplogEntry::Start(_) => Some(e.oplog_index),
            _ => None,
        })
        .collect();
    for e in &oplog {
        if let PublicOplogEntry::Error(params) = &e.entry {
            assert!(
                start_indices.contains(&params.retry_from),
                "S2: Error.retry_from must identify the durable call Start; \
                 retry_from={:?}, error={:?}",
                params.retry_from,
                params.error,
            );
        }
    }
    let send_starts: HashSet<_> = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params) if params.function_name == "http::client::send" => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        send_starts.len(),
        inv_a + pay_a + ship_a + mail_a,
        "each guest attempt must append a distinct durable send, without hidden host retries"
    );
    assert!(
        oplog.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::Cancelled(params) if send_starts.contains(&params.start_index)
        )),
        "the timed-out request must have a recorded cancellation"
    );
    assert!(
        oplog
            .iter()
            .all(|entry| !matches!(entry.entry, PublicOplogEntry::Revert(_))),
        "guest retries must retain earlier attempts rather than rewind history"
    );

    Ok(())
}

/// ---------------------------------------------------------------------------
/// Scenario 3 — process crash mid-workflow.
///
/// Hold the email response after the peer applies the effect. Arrival of
/// this sequential request proves inventory/payment/shipment completed.
/// Crash with the response still withheld, then release it and verify
/// recovery without repeating the completed prefix. Recovery sends the
/// interrupted email request once more, and this peer applies it again
/// because it does not deduplicate requests.
/// ---------------------------------------------------------------------------
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn ts_v2_s3_process_crash_mid_workflow(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_ts")] agent_sdk_ts: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, v2_overrides()).await?;

    let backend = start_chaos_backend().await;

    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_ts)
        .store()
        .await?;

    let agent_id = agent_key!("CheckoutAgentV2", "ord-s3-v2");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), HashMap::new(), Vec::new())
        .await?;

    let held_email = backend.hold_email_response();
    let invocation_key = IdempotencyKey::fresh();

    // Fire-and-forget: invoke the checkout, then crash the worker mid-flight.
    executor
        .invoke_agent_with_key(
            &component,
            &agent_id,
            &invocation_key,
            "checkout",
            checkout_args("127.0.0.1", backend.port),
        )
        .await?;

    within(SETTLE_TIMEOUT, "the email request", held_email.arrived).await??;
    assert_eq!(
        backend.snapshot().await,
        EndpointCounts::new(1, 1, 1, 1),
        "S3: the peer applied all effects, but the email response is still withheld"
    );
    assert_eq!(
        backend.attempts_snapshot(),
        EndpointCounts::new(1, 1, 1, 1),
        "S3: crash only after the three completed steps and the first pending email request"
    );
    let pending_oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(
        !pending_oplog.iter().any(|entry| matches!(
            &entry.entry,
            PublicOplogEntry::AgentInvocationFinished(params)
                if params.method_name.as_deref() == Some("checkout")
        )),
        "S3: checkout must still be pending while the email response is held"
    );

    tracing::info!("S3: simulating crash mid-workflow");
    let crash_result = executor.simulated_crash(&worker_id).await;
    // Release even on a failed crash, and tolerate the old connection being
    // gone. Recovery requests are not held by this one-shot peer gate.
    let _ = held_email.release.send(());
    crash_result?;

    // Wait for the agent to settle.
    let metadata = executor
        .wait_for_statuses(
            &worker_id,
            &[AgentStatus::Idle, AgentStatus::Failed],
            RECOVERY_TIMEOUT,
        )
        .await?;

    let EndpointCounts {
        inventory: inv,
        payment: pay,
        shipment: ship,
        email: mail,
    } = backend.snapshot().await;
    let EndpointCounts {
        inventory: inv_a,
        payment: pay_a,
        shipment: ship_a,
        email: mail_a,
    } = backend.attempts_snapshot();
    eprintln!(
        "S3 final counts: inventory={inv} payment={pay} shipment={ship} email={mail} \
         status={:?}; attempts: inventory={inv_a} payment={pay_a} shipment={ship_a} email={mail_a}",
        metadata.status
    );

    assert_eq!(
        metadata.status,
        AgentStatus::Idle,
        "S3: agent must reach Idle (recovered via oplog replay), got {:?}",
        metadata.status
    );
    assert_eq!(
        inv, 1,
        "S3: /inventory must NOT be re-executed after crash, observed {inv}"
    );
    assert_eq!(
        pay, 1,
        "S3: /payment must NOT be re-executed after crash, observed {pay}"
    );
    assert_eq!(
        ship, 1,
        "S3: /shipment must NOT be re-executed after crash, observed {ship}"
    );
    assert_eq!(
        (inv_a, pay_a, ship_a),
        (1, 1, 1),
        "S3: completed prefix must not even be requested again"
    );
    // The crash drops the held email request, and recovery repairs it with
    // exactly one new request. A single attempt means the crash interrupted
    // nothing; more attempts mean recovery repeats the in-flight request.
    assert_eq!(
        (mail, mail_a),
        (2, 2),
        "S3: recovery must re-issue the interrupted email exactly once"
    );

    let recovered = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &invocation_key,
            "checkout",
            checkout_args("127.0.0.1", backend.port),
        )
        .await?
        .into_typed::<bool>()?;
    assert!(
        recovered,
        "S3: the interrupted checkout must return success"
    );
    assert_eq!(
        backend.snapshot().await,
        EndpointCounts::new(inv, pay, ship, mail)
    );
    let recovered_oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        recovered_oplog
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationFinished(params)
                    if params.method_name.as_deref() == Some("checkout")
            ))
            .count(),
        1,
        "S3: recovery must finish the interrupted checkout exactly once"
    );
    assert!(
        recovered_oplog
            .iter()
            .all(|entry| !matches!(entry.entry, PublicOplogEntry::Revert(_)))
    );

    let next = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "checkout",
            checkout_args("127.0.0.1", backend.port),
        )
        .await?
        .into_typed::<bool>()?;
    assert!(
        next,
        "S3: a fresh checkout must make progress after recovery"
    );
    assert_eq!(
        backend.snapshot().await,
        EndpointCounts::new(2, 2, 2, mail + 1)
    );
    assert_eq!(
        backend.attempts_snapshot(),
        EndpointCounts::new(2, 2, 2, mail_a + 1)
    );

    Ok(())
}

/// ---------------------------------------------------------------------------
/// Scenario 4 — sustained 70% failure rate on all four endpoints.
///
/// Mirrors `~/projects/craft/golem/scripts/s4-high-chaos.sh`:
///   1. Set `failureRate = 0.7` on every endpoint.
///   2. Trigger `CheckoutAgentV2.checkout` (chaos stays on the whole time).
///   3. Wait for the agent to reach `Idle`.
///   4. Assert each endpoint succeeded exactly once.
///
/// What the user observes: V2 typically fails on the very first /inventory
/// POST. The host status-code retry fires once, the next 500 reaches user
/// code which throws, the default trap-retry policy gives up after 3
/// attempts and the agent ends in `Failed` with all four counts at 0.
/// ---------------------------------------------------------------------------
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn ts_v2_s4_sustained_70_percent_chaos(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_ts")] agent_sdk_ts: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, v2_overrides()).await?;

    let backend = start_chaos_backend().await;

    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_ts)
        .store()
        .await?;

    let agent_id = agent_key!("CheckoutAgentV2", "ord-s4-v2");
    let _worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), HashMap::new(), Vec::new())
        .await?;

    // 70% failure rate on all four endpoints — sustained for the full
    // duration of the workflow.
    let chaos = EndpointChaos {
        failure_rate: 0.7,
        ..Default::default()
    };
    backend.set_inventory(chaos.clone()).await;
    backend.set_payment(chaos.clone()).await;
    backend.set_shipment(chaos.clone()).await;
    backend.set_email(chaos).await;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "checkout",
            checkout_args("127.0.0.1", backend.port),
        )
        .await?
        .into_typed::<bool>()?;

    let EndpointCounts {
        inventory: inv,
        payment: pay,
        shipment: ship,
        email: mail,
    } = backend.snapshot().await;
    eprintln!("S4 final counts: inventory={inv} payment={pay} shipment={ship} email={mail}");

    assert!(
        result,
        "S4: agent must complete successfully despite 70% failure rate"
    );
    assert_eq!(
        inv, 1,
        "S4: inventory must succeed exactly once, observed {inv}"
    );
    assert_eq!(
        pay, 1,
        "S4: payment must succeed exactly once, observed {pay}"
    );
    assert_eq!(
        ship, 1,
        "S4: shipment must succeed exactly once, observed {ship}"
    );
    assert_eq!(
        mail, 1,
        "S4: email must succeed exactly once, observed {mail}"
    );

    Ok(())
}
