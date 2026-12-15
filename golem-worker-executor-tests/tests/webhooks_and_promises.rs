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

//! The webhooks and promises of an owner live in its oplog. A webhook delivery and a promise send
//! go through one append path, which stores the send before it accepts it and starts nothing on
//! the way. These tests write the webhook and promise records into the oplog of a real agent and
//! send to it through that path.
//!
//! An owner that runs a stored webhook delivery traps, because no agent has a webhook handler
//! yet. So the owner of each test that keeps a delivery is failed, which keeps its deliveries
//! pending, and the test of a sleeping owner holds the owner before it chooses work.

use crate::Tracing;

use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::agent::{PromiseState, WebhookState};
use golem_common::model::caller::Caller;
use golem_common::model::component::ComponentDto;
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::{OplogEntry, OplogPayload};
use golem_common::model::webhook::{WebhookHeader, WebhookKind, WebhookOptions, WebhookRequest};
use golem_common::model::{
    AgentFingerprint, AgentInvocation, AgentStatus, AgentStatusRecord, InvocationId, OwnedAgentId,
    StoredAgentInvocationPayload,
};
use golem_common::schema::{SchemaGraph, SchemaType, SchemaValue};
use golem_common::{agent_key, data_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor::services::golem_config::OplogConfig;
use golem_worker_executor::worker::{OwnerSend, SendOutcome};
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides, TestWorkerExecutor,
    WorkerExecutorTestDependencies, agent_oplog_length, callers, start_with_overrides,
    take_agent_oplog_over_at_epoch,
};
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);

/// The number of the owner's webhook.
const WEBHOOK: u64 = 0;
/// The number of the owner's promise.
const PROMISE: u64 = 1;
/// How long a test waits for an event before it fails.
const WAIT: Duration = Duration::from_secs(60);

/// An agent with a multishot webhook and an open promise in its oplog, and the executor that
/// runs it.
struct Owner {
    executor: TestWorkerExecutor,
    overrides: TestExecutorOverrides,
    component: ComponentDto,
    agent: ParsedAgentKey,
    id: OwnedAgentId,
    fingerprint: AgentFingerprint,
}

impl Owner {
    /// Starts an executor with `overrides`, creates the agent `name`, and appends the webhook
    /// and the promise to its oplog. The agent is idle and loaded.
    async fn create(
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
        host_api_tests: &PrecompiledComponent,
        name: &str,
        overrides: TestExecutorOverrides,
    ) -> anyhow::Result<Self> {
        let executor = start_with_overrides(deps, context, overrides.clone()).await?;
        let component = executor
            .component_dep(&context.default_environment_id, host_api_tests)
            .store()
            .await?;
        let agent = agent_key!("GolemHostApi", name);
        let id = executor.start_agent(&component.id, agent.clone()).await?;
        let fingerprint = executor.agent_fingerprint(&id.agent_id).await?;
        for entry in [
            OplogEntry::webhook_created(
                WEBHOOK,
                WebhookKind::Multishot,
                Box::new(WebhookOptions {
                    methods: vec!["POST".to_string()],
                    max_body_bytes: 1024,
                    buffered_count: 4,
                }),
                None,
            ),
            OplogEntry::promise_created(
                PROMISE,
                OplogPayload::Inline(Box::new(SchemaGraph::anonymous(SchemaType::u64()))),
                InvocationId(uuid::Uuid::new_v4()),
                None,
            ),
        ] {
            executor
                .add_and_commit_oplog_entry(&id.agent_id, entry)
                .await?;
        }
        Ok(Self {
            executor,
            overrides,
            component,
            agent,
            id,
            fingerprint,
        })
    }

    /// Stops the executor and starts a new one over the same storage. The new executor does not
    /// load the owner until something asks for it.
    async fn restart(
        self,
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
    ) -> anyhow::Result<Self> {
        let Self {
            executor,
            overrides,
            component,
            agent,
            id,
            fingerprint,
        } = self;
        drop(executor);
        Ok(Self {
            executor: start_with_overrides(deps, context, overrides.clone()).await?,
            overrides,
            component,
            agent,
            id,
            fingerprint,
        })
    }

    /// Fails the owner with an invocation that traps and allows no retry.
    async fn fail(&self) -> anyhow::Result<()> {
        let failure = self
            .executor
            .invoke_and_await_agent(
                &self.component,
                &self.agent,
                "fail_with_custom_max_retries",
                data_value!(0u64),
            )
            .await;
        assert!(failure.is_err(), "the failing invocation returned");
        self.executor
            .wait_for_status(&self.id, AgentStatus::Failed, WAIT)
            .await?;
        assert_eq!(self.status().await?.status, AgentStatus::Failed);
        Ok(())
    }

    async fn send(&self, send: OwnerSend) -> Result<SendOutcome, WorkerExecutorError> {
        self.executor
            .send_to_owner(&self.id.agent_id, self.fingerprint, send)
            .await
    }

    async fn status(&self) -> anyhow::Result<AgentStatusRecord> {
        self.executor.attached_agent_status(&self.id.agent_id).await
    }

    /// The request of the stored webhook delivery `invocation_id`, read from the oplog storage.
    async fn stored_request(&self, invocation_id: InvocationId) -> Option<WebhookRequest> {
        for entry in self.executor.stored_oplog(&self.id.agent_id).await {
            if let OplogEntry::PendingAgentInvocation {
                invocation_id: stored,
                payload,
                ..
            } = entry
                && stored == invocation_id
            {
                let StoredAgentInvocationPayload::WebhookDelivery { request, .. } = self
                    .executor
                    .stored_payload(&self.id.agent_id, payload)
                    .await
                    .expect("the stored delivery payload reads")
                else {
                    panic!("the pending invocation {invocation_id} is not a webhook delivery");
                };
                return Some(*request);
            }
        }
        None
    }

    /// Whether the stored oplog holds an `AgentInvocationStarted` of `invocation_id`.
    async fn started(&self, invocation_id: InvocationId) -> bool {
        self.executor
            .stored_oplog(&self.id.agent_id)
            .await
            .iter()
            .any(|entry| {
                matches!(entry, OplogEntry::AgentInvocationStarted { invocation_id: started, .. }
                    if *started == invocation_id)
            })
    }

    /// The values sent to the promise, in the stored oplog.
    async fn stored_promise_values(&self) -> Vec<SchemaValue> {
        let mut values = Vec::new();
        for entry in self.executor.stored_oplog(&self.id.agent_id).await {
            if let OplogEntry::PromiseCompleted { number, value, .. } = entry
                && number == PROMISE
            {
                let value = self
                    .executor
                    .stored_payload(&self.id.agent_id, value)
                    .await
                    .expect("the stored promise value reads");
                values.push(value.value().clone());
            }
        }
        values
    }

    /// Fails the owner, then stores the delivery of `invocation_id` and the send of `value` to
    /// the promise.
    async fn fail_and_send(&self, invocation_id: InvocationId, value: u64) -> anyhow::Result<()> {
        self.fail().await?;
        assert_eq!(
            self.send(delivery(invocation_id)).await?,
            SendOutcome::Accepted
        );
        assert_eq!(
            self.send(promise_value(value)).await?,
            SendOutcome::Accepted
        );
        Ok(())
    }
}

/// A request with a repeated header and a body that is not UTF-8.
fn request() -> WebhookRequest {
    WebhookRequest {
        method: "POST".to_string(),
        headers: vec![
            WebhookHeader {
                name: "x-signature".to_string(),
                value: b"first".to_vec(),
            },
            WebhookHeader {
                name: "x-signature".to_string(),
                value: vec![0xff, 0x00],
            },
        ],
        body: vec![0x00, 0x9f, 0x92, 0x96, 0xff],
    }
}

fn delivery(invocation_id: InvocationId) -> OwnerSend {
    OwnerSend::WebhookDelivery {
        invocation_id,
        webhook_number: WEBHOOK,
        request: request(),
        caller: Caller::anonymous(),
    }
}

fn promise_value(value: u64) -> OwnerSend {
    OwnerSend::PromiseValue {
        number: PROMISE,
        value: SchemaValue::U64(value),
    }
}

/// Checks that `status` holds the one stored delivery `invocation_id` of the webhook and a sent
/// promise.
fn assert_holds_the_delivery_and_the_sent_promise(
    status: &AgentStatusRecord,
    invocation_id: InvocationId,
) {
    let webhook = &status.webhooks[&WEBHOOK];
    assert_eq!(webhook.state, WebhookState::Open);
    assert_eq!(webhook.pending_count, 1);
    assert_eq!(webhook.pending_bytes, request().size_bytes());
    assert_eq!(
        status
            .webhook_deliveries
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        vec![invocation_id]
    );
    assert!(
        status
            .pending_invocations
            .iter()
            .any(|pending| pending.has_idempotency_key(&invocation_id)),
        "the delivery is a pending invocation of the owner"
    );
    assert_eq!(status.promises[&PROMISE].state, PromiseState::Sent);
    assert!(status.promises[&PROMISE].value_entry.is_some());
    assert_eq!(status.next_webhook_or_promise_number, Some(PROMISE + 1));
}

/// Checks that the webhook and promise fields of `after` equal those of `before`.
fn assert_same_webhooks_and_promises(before: &AgentStatusRecord, after: &AgentStatusRecord) {
    assert_eq!(after.webhooks, before.webhooks);
    assert_eq!(after.promises, before.promises);
    assert_eq!(after.webhook_deliveries, before.webhook_deliveries);
    assert_eq!(
        after.next_webhook_or_promise_number,
        before.next_webhook_or_promise_number
    );
}

/// Archives the oplogs of idle agents within a second, into the compressed level only.
fn archiving_overrides() -> TestExecutorOverrides {
    TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.oplog = OplogConfig {
                indexed_storage_layers: 2,
                blob_storage_layers: 0,
                archive_interval: Duration::from_secs(1),
                entry_count_limit: 5,
                ..Default::default()
            };
        })),
        ..Default::default()
    }
}

#[test]
#[timeout("4m")]
async fn a_send_to_a_sleeping_owner_is_stored_before_it_is_accepted_and_runs_nothing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let owner = Owner::create(
        deps,
        &context,
        host_api_tests,
        "sleeping-owner",
        TestExecutorOverrides::default(),
    )
    .await?
    .restart(deps, &context)
    .await?;
    assert!(
        !owner.executor.worker_is_cached(&owner.id).await,
        "the owner sleeps"
    );
    let (woken, release) = owner
        .executor
        .gate_next_prepared_instance(&owner.id.agent_id);

    let invocation_id = InvocationId(uuid::Uuid::new_v4());
    assert_eq!(
        owner.send(delivery(invocation_id)).await?,
        SendOutcome::Accepted
    );
    assert_eq!(
        owner.stored_request(invocation_id).await,
        Some(request()),
        "the delivery is in the oplog storage when it is accepted"
    );
    assert_eq!(owner.send(promise_value(17)).await?, SendOutcome::Accepted);
    assert_eq!(
        owner.stored_promise_values().await,
        vec![SchemaValue::U64(17)],
        "the promise send is in the oplog storage when it is accepted"
    );

    tokio::time::timeout(WAIT, woken)
        .await
        .map_err(|_| anyhow::anyhow!("the accepted sends did not wake the owner"))??;
    assert!(
        !owner.started(invocation_id).await,
        "accepting the delivery started no invocation"
    );
    drop(release);
    Ok(())
}

#[test]
#[timeout("4m")]
async fn a_failed_owner_keeps_its_sends_and_still_refuses_an_ordinary_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let owner = Owner::create(
        deps,
        &context,
        host_api_tests,
        "failed-owner",
        TestExecutorOverrides::default(),
    )
    .await?;
    let invocation_id = InvocationId(uuid::Uuid::new_v4());

    owner.fail_and_send(invocation_id, 23).await?;

    let status = owner.status().await?;
    assert_eq!(status.status, AgentStatus::Failed, "the owner stays failed");
    assert_holds_the_delivery_and_the_sent_promise(&status, invocation_id);
    assert_eq!(owner.stored_request(invocation_id).await, Some(request()));
    assert_eq!(
        owner.stored_promise_values().await,
        vec![SchemaValue::U64(23)]
    );
    assert!(!owner.started(invocation_id).await);

    let worker = owner
        .executor
        .active_agent(&owner.id)
        .await
        .expect("the owner is loaded")
        .primary();
    let refusal = match worker
        .invoke(create_promise(InvocationId(uuid::Uuid::new_v4())))
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("a failed owner accepted an ordinary invocation"),
    };
    assert!(
        matches!(
            refusal,
            WorkerExecutorError::PreviousInvocationFailed { .. }
        ),
        "unexpected admission error: {refusal:#}"
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn webhook_and_promise_records_and_pending_deliveries_survive_an_executor_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let owner = Owner::create(
        deps,
        &context,
        host_api_tests,
        "restarted-owner",
        TestExecutorOverrides::default(),
    )
    .await?;
    let invocation_id = InvocationId(uuid::Uuid::new_v4());
    owner.fail_and_send(invocation_id, 29).await?;
    let before = owner.status().await?;

    let owner = owner.restart(deps, &context).await?;

    let after = owner.status().await?;
    assert_eq!(after.status, AgentStatus::Failed);
    assert_holds_the_delivery_and_the_sent_promise(&after, invocation_id);
    assert_same_webhooks_and_promises(&before, &after);
    assert_eq!(owner.stored_request(invocation_id).await, Some(request()));
    assert_eq!(
        owner.stored_promise_values().await,
        vec![SchemaValue::U64(29)]
    );
    assert_eq!(
        owner.send(promise_value(31)).await?,
        SendOutcome::Refused(golem_worker_executor::worker::SendRefusal::PromiseAlreadySent),
        "the restarted owner still holds the first value"
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn webhook_and_promise_records_and_pending_deliveries_survive_an_archive(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let owner = Owner::create(
        deps,
        &context,
        host_api_tests,
        "archived-owner",
        archiving_overrides(),
    )
    .await?;
    let invocation_id = InvocationId(uuid::Uuid::new_v4());
    owner.fail_and_send(invocation_id, 37).await?;
    let before = owner.status().await?;

    let deadline = tokio::time::Instant::now() + WAIT;
    while agent_oplog_length(deps, &context, &owner.id).await? > 0 {
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "the oplog of the owner was not archived"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let owner = owner.restart(deps, &context).await?;

    let after = owner.status().await?;
    assert_eq!(after.status, AgentStatus::Failed);
    assert_holds_the_delivery_and_the_sent_promise(&after, invocation_id);
    assert_same_webhooks_and_promises(&before, &after);
    assert_eq!(owner.stored_request(invocation_id).await, Some(request()));
    assert_eq!(
        owner.stored_promise_values().await,
        vec![SchemaValue::U64(37)]
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn deleting_the_owner_removes_its_webhook_and_promise_records(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let owner = Owner::create(
        deps,
        &context,
        host_api_tests,
        "deleted-owner",
        TestExecutorOverrides::default(),
    )
    .await?;
    owner
        .fail_and_send(InvocationId(uuid::Uuid::new_v4()), 41)
        .await?;

    owner.executor.delete_worker(&owner.id).await?;
    let successor = owner
        .executor
        .start_agent(&owner.component.id, owner.agent.clone())
        .await?;

    let status = owner
        .executor
        .attached_agent_status(&successor.agent_id)
        .await?;
    assert!(status.webhooks.is_empty());
    assert!(status.promises.is_empty());
    assert!(status.webhook_deliveries.is_empty());
    assert_eq!(status.next_webhook_or_promise_number, Some(0));
    assert!(
        owner.send(promise_value(43)).await.is_err(),
        "a send to the deleted incarnation reaches no owner"
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn a_send_to_a_fenced_owner_is_refused_and_not_stored(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let owner = Owner::create(
        deps,
        &context,
        host_api_tests,
        "fenced-owner",
        TestExecutorOverrides::default(),
    )
    .await?;

    take_agent_oplog_over_at_epoch(deps, &context, &owner.id, 1).await?;

    let refusal = owner
        .send(promise_value(47))
        .await
        .expect_err("a fenced owner must not accept a send");
    assert!(
        matches!(refusal, WorkerExecutorError::OplogFenced { .. }),
        "unexpected refusal: {refusal:#}"
    );
    assert!(
        owner.stored_promise_values().await.is_empty(),
        "the stale writer stored no send"
    );
    Ok(())
}

/// Keeps no invocation result in the status or in the result cache, so a finished invocation is
/// found only in the result index of the oplog. The one-bit filter makes the status give up its
/// exact result map at the first result.
fn no_recent_results() -> TestExecutorOverrides {
    TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.invocation_results.recent_capacity = 0;
            config.invocation_results.hydrated_cache_capacity = 0;
            config.invocation_results.bloom_bits = 1;
            config.invocation_results.bloom_hashes = 1;
        })),
        ..Default::default()
    }
}

fn create_promise(idempotency_key: InvocationId) -> AgentInvocation {
    AgentInvocation::AgentMethod {
        idempotency_key,
        method_name: "create_promise".to_string(),
        allow_streams: false,
        input: data_value!().into_parts().1.try_into().unwrap(),
        invocation_context: InvocationContextStack::fresh(),
        caller: callers::anonymous(),
        scope_card: None,
    }
}

fn is_idempotency_conflict(error: &WorkerExecutorError) -> bool {
    matches!(error, WorkerExecutorError::InvalidRequest { details } if details.starts_with("IdempotencyConflict:"))
}

#[test]
#[timeout("4m")]
async fn a_delivery_with_the_id_of_an_evicted_result_is_a_conflict(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let owner = Owner::create(
        deps,
        &context,
        host_api_tests,
        "owner-without-recent-results",
        no_recent_results(),
    )
    .await?;
    let invocation_id = InvocationId(uuid::Uuid::new_v4());
    owner
        .executor
        .active_agent(&owner.id)
        .await
        .expect("the owner is loaded")
        .primary()
        .invoke_and_await(create_promise(invocation_id))
        .await?;
    let results = owner.status().await?.invocation_results;
    assert!(
        results.might_contain(&invocation_id) && !results.contains_key(&invocation_id),
        "the result of the invocation is only in the result index"
    );

    let refusal = owner
        .send(delivery(invocation_id))
        .await
        .expect_err("a delivery must not reuse the ID of a finished invocation");

    assert!(
        is_idempotency_conflict(&refusal),
        "unexpected refusal: {refusal:#}"
    );
    assert!(
        !owner
            .status()
            .await?
            .webhook_deliveries
            .contains_key(&invocation_id),
        "the owner stored no delivery"
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn a_delivery_sent_again_is_stored_once_and_a_changed_request_is_a_conflict(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let owner = Owner::create(
        deps,
        &context,
        host_api_tests,
        "repeated-delivery-owner",
        TestExecutorOverrides::default(),
    )
    .await?;
    owner.fail().await?;
    let invocation_id = InvocationId(uuid::Uuid::new_v4());
    assert_eq!(
        owner.send(delivery(invocation_id)).await?,
        SendOutcome::Accepted
    );

    let repeated = owner.send(delivery(invocation_id)).await?;
    let mut changed_request = request();
    changed_request.body.push(0x01);
    let changed = owner
        .send(OwnerSend::WebhookDelivery {
            invocation_id,
            webhook_number: WEBHOOK,
            request: changed_request,
            caller: Caller::anonymous(),
        })
        .await
        .expect_err("a changed request must not reuse the ID of a stored delivery");

    assert_eq!(
        repeated,
        SendOutcome::AlreadyAccepted,
        "the same request, accepted at a later time, is the same delivery"
    );
    assert!(
        is_idempotency_conflict(&changed),
        "unexpected refusal: {changed:#}"
    );
    assert_eq!(
        owner.stored_request(invocation_id).await,
        Some(request()),
        "the first request stays stored"
    );
    assert_eq!(
        owner.status().await?.webhooks[&WEBHOOK].pending_count,
        1,
        "the webhook holds one delivery"
    );
    Ok(())
}
