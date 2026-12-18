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
use golem_common::model::agent::{FinishedTarget, PromiseRecord, PromiseState, WebhookState};
use golem_common::model::caller::Caller;
use golem_common::model::component::ComponentDto;
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::{OplogEntry, OplogIndex, OplogPayload};
use golem_common::model::webhook::{WebhookHeader, WebhookKind, WebhookOptions, WebhookRequest};
use golem_common::model::{
    AgentFingerprint, AgentId, AgentInvocation, AgentStatus, AgentStatusRecord, IdempotencyKey,
    InvocationId, OwnedAgentId, StoredAgentInvocationPayload,
};
use golem_common::schema::{SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue};
use golem_common::{agent_key, data_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::storage::blob::{BlobStorageNamespace, NormalizedBlobPath};
use golem_test_framework::dsl::{TestDsl, poll_until, within};
use golem_worker_executor::services::golem_config::OplogConfig;
use golem_worker_executor::storage::keyvalue::KeyValueStorageError;
use golem_worker_executor::storage::keyvalue::fault_injecting::{
    FaultInjectingKeyValueStorage, KeyValueStorageFaults,
};
use golem_worker_executor::worker::{OwnerSend, SendOutcome, SendRefusal};
use golem_worker_executor_test_utils::{
    BlobStorageDecorator, BlobStorageInner, LastUniqueId, PrecompiledComponent, TestContext,
    TestExecutorOverrides, TestWorkerExecutor, WorkerExecutorTestDependencies, WrappedBlobStorage,
    agent_oplog_length, callers, start_with_overrides, take_agent_oplog_over_at_epoch,
};
use pretty_assertions::assert_eq;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::Notify;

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
        self.restart_after_stop(deps, context, || ()).await
    }

    /// [`Self::restart`], with `after_stop` called once the stopped executor refuses to start
    /// agents and before the new executor starts.
    async fn restart_after_stop(
        self,
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
        after_stop: impl FnOnce(),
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
        after_stop();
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

    /// The index of the first value sent to the promise, in the stored oplog.
    async fn stored_promise_value_index(&self) -> Option<OplogIndex> {
        self.executor
            .stored_oplog(&self.id.agent_id)
            .await
            .iter()
            .zip(1..)
            .find_map(|(entry, position)| {
                matches!(entry, OplogEntry::PromiseCompleted { number, .. } if *number == PROMISE)
                    .then(|| OplogIndex::from_u64(position))
            })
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
    assert!(
        !status.promises.contains_key(&PROMISE),
        "the first send finishes the promise"
    );
    assert!(matches!(
        status
            .finished_targets
            .get(PROMISE)
            .map(|record| &record.target),
        Some(FinishedTarget::Promise(PromiseRecord {
            state: PromiseState::Sent(_),
            ..
        }))
    ));
    assert_eq!(status.next_webhook_or_promise_number, Some(PROMISE + 1));
}

/// Checks that the webhook and promise fields of `after` equal those of `before`.
fn assert_same_webhooks_and_promises(before: &AgentStatusRecord, after: &AgentStatusRecord) {
    assert_eq!(after.webhooks, before.webhooks);
    assert_eq!(after.promises, before.promises);
    assert_eq!(after.webhook_deliveries, before.webhook_deliveries);
    assert_eq!(after.finished_targets, before.finished_targets);
    assert_eq!(after.latest_promise_send, before.latest_promise_send);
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
    assert!(status.finished_targets.is_empty());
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
        ancestors: Default::default(),
        idempotency_key,
        method_name: "create_promise".to_string(),
        allow_streams: false,
        input: data_value!().into_parts().1.try_into().unwrap(),
        invocation_context: InvocationContextStack::fresh(),
        caller: callers::anonymous(),
        parent_invocation: None,
        scope_card: None,
        authority: None,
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

/// The external oplog payloads in blob storage, by agent. It can pause the next upload of one
/// agent's payload after the upload stored it.
#[derive(Debug, Default)]
pub(crate) struct PayloadBlobs {
    uploads: Mutex<Vec<(AgentId, PathBuf)>>,
    stored: Mutex<HashSet<(AgentId, PathBuf)>>,
    pause_next_upload: Mutex<Option<AgentId>>,
    upload_paused: Notify,
    release_upload: Notify,
}

impl PayloadBlobs {
    pub(crate) fn uploads(&self, agent_id: &AgentId) -> Vec<PathBuf> {
        self.uploads
            .lock()
            .unwrap()
            .iter()
            .filter(|(agent, _)| agent == agent_id)
            .map(|(_, path)| path.clone())
            .collect()
    }

    pub(crate) fn stored(&self, agent_id: &AgentId) -> HashSet<PathBuf> {
        self.stored
            .lock()
            .unwrap()
            .iter()
            .filter(|(agent, _)| agent == agent_id)
            .map(|(_, path)| path.clone())
            .collect()
    }

    fn payload_of(namespace: &BlobStorageNamespace, path: &Path) -> Option<(AgentId, PathBuf)> {
        match namespace {
            BlobStorageNamespace::OplogPayload { agent_id, .. } => {
                Some((*agent_id, path.to_path_buf()))
            }
            _ => None,
        }
    }
}

#[async_trait::async_trait]
impl BlobStorageDecorator for PayloadBlobs {
    async fn put_raw_at(
        &self,
        inner: &WrappedBlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        data: &[u8],
    ) -> anyhow::Result<()> {
        let payload = Self::payload_of(&namespace, path.as_ref());
        inner
            .put_raw_at(target_label, op_label, namespace, path, data)
            .await?;
        if let Some((agent_id, path)) = payload {
            self.uploads.lock().unwrap().push((agent_id, path.clone()));
            self.stored.lock().unwrap().insert((agent_id, path));
            let pause = {
                let mut paused_agent = self.pause_next_upload.lock().unwrap();
                let pause = *paused_agent == Some(agent_id);
                if pause {
                    *paused_agent = None;
                }
                pause
            };
            if pause {
                self.upload_paused.notify_one();
                self.release_upload.notified().await;
            }
        }
        Ok(())
    }

    async fn delete_at(
        &self,
        inner: &WrappedBlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<()> {
        let payload = Self::payload_of(&namespace, path.as_ref());
        inner
            .delete_at(target_label, op_label, namespace, path)
            .await?;
        if let Some(payload) = payload {
            self.stored.lock().unwrap().remove(&payload);
        }
        Ok(())
    }
}

/// Keeps every oplog payload of more than one byte in blob storage, and tracks it in `blobs`.
pub(crate) fn external_payloads(blobs: &Arc<PayloadBlobs>) -> TestExecutorOverrides {
    TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.oplog.max_payload_size = 1;
        })),
        wrap_blob_storage: Some(blobs.clone().wrap_blob_storage()),
        ..Default::default()
    }
}

fn webhook_closed() -> SendOutcome {
    SendOutcome::Refused(SendRefusal::WebhookNotOpen(WebhookState::Closed))
}

#[test]
#[timeout("4m")]
async fn a_delivery_to_a_closed_webhook_uploads_nothing_and_appends_nothing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let blobs = Arc::new(PayloadBlobs::default());
    let owner = Owner::create(
        deps,
        &context,
        host_api_tests,
        "closed-webhook-owner",
        external_payloads(&blobs),
    )
    .await?;
    owner
        .executor
        .add_and_commit_oplog_entry(&owner.id.agent_id, OplogEntry::webhook_closed(WEBHOOK))
        .await?;
    let uploads = blobs.uploads(&owner.id.agent_id);
    let length = agent_oplog_length(deps, &context, &owner.id).await?;

    assert_eq!(
        owner
            .send(delivery(InvocationId(uuid::Uuid::new_v4())))
            .await?,
        webhook_closed()
    );

    assert_eq!(
        blobs.uploads(&owner.id.agent_id),
        uploads,
        "the refused delivery uploaded no request"
    );
    assert_eq!(agent_oplog_length(deps, &context, &owner.id).await?, length);
    Ok(())
}

#[test]
#[timeout("4m")]
async fn a_delivery_that_loses_to_a_close_during_its_upload_deletes_its_request(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let blobs = Arc::new(PayloadBlobs::default());
    let owner = Owner::create(
        deps,
        &context,
        host_api_tests,
        "closed-during-upload-owner",
        external_payloads(&blobs),
    )
    .await?;
    let uploads = blobs.uploads(&owner.id.agent_id).len();
    let stored = blobs.stored(&owner.id.agent_id);
    let length = agent_oplog_length(deps, &context, &owner.id).await?;
    let invocation_id = InvocationId(uuid::Uuid::new_v4());

    *blobs.pause_next_upload.lock().unwrap() = Some(owner.id.agent_id);
    let (sent, closed) = tokio::join!(owner.send(delivery(invocation_id)), async {
        within(
            WAIT,
            "the upload of the request",
            blobs.upload_paused.notified(),
        )
        .await?;
        owner
            .executor
            .add_and_commit_oplog_entry(&owner.id.agent_id, OplogEntry::webhook_closed(WEBHOOK))
            .await?;
        blobs.release_upload.notify_one();
        anyhow::Ok(())
    });
    closed?;

    assert_eq!(sent?, webhook_closed());
    assert_eq!(
        blobs.uploads(&owner.id.agent_id).len(),
        uploads + 1,
        "the delivery uploaded its request once"
    );
    assert_eq!(
        blobs.stored(&owner.id.agent_id),
        stored,
        "the refused delivery deleted its request"
    );
    assert_eq!(
        agent_oplog_length(deps, &context, &owner.id).await?,
        length + 1,
        "only the close is appended"
    );
    assert_eq!(owner.stored_request(invocation_id).await, None);
    Ok(())
}

#[test]
#[timeout("4m")]
async fn a_promise_send_that_loses_to_a_concurrent_send_deletes_its_value(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let blobs = Arc::new(PayloadBlobs::default());
    let owner = Owner::create(
        deps,
        &context,
        host_api_tests,
        "concurrent-promise-owner",
        external_payloads(&blobs),
    )
    .await?;
    let stored = blobs.stored(&owner.id.agent_id);

    *blobs.pause_next_upload.lock().unwrap() = Some(owner.id.agent_id);
    let (losing, winning) = tokio::join!(owner.send(promise_value(1)), async {
        within(
            WAIT,
            "the upload of the first value",
            blobs.upload_paused.notified(),
        )
        .await?;
        let winning = owner.send(promise_value(2)).await;
        blobs.release_upload.notify_one();
        anyhow::Ok(winning?)
    });

    assert_eq!(
        winning?,
        SendOutcome::Accepted,
        "the second send wins while the first one uploads"
    );
    assert_eq!(
        losing?,
        SendOutcome::Refused(SendRefusal::PromiseAlreadySent)
    );
    assert_eq!(
        blobs.stored(&owner.id.agent_id).difference(&stored).count(),
        1,
        "the losing send deleted its value, and the winning value stays"
    );
    assert_eq!(
        owner.stored_promise_values().await,
        vec![SchemaValue::U64(2)],
        "the stored value is the winning one, and it reads"
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn a_never_live_fork_answers_a_known_delivery_and_refuses_fresh_sends(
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
        "never-live-source",
        TestExecutorOverrides::default(),
    )
    .await?;
    owner.fail().await?;
    let known = InvocationId(uuid::Uuid::new_v4());
    assert_eq!(owner.send(delivery(known)).await?, SendOutcome::Accepted);
    let cut = owner
        .executor
        .get_oplog(&owner.id, OplogIndex::INITIAL)
        .await?
        .last()
        .map(|entry| entry.oplog_index)
        .expect("the oplog of the source is not empty");
    let fork = owner
        .executor
        .fork_worker_never_live(&owner.id, cut)
        .await?;
    let fingerprint = owner.executor.agent_fingerprint(&fork.agent_id).await?;
    let send = |send| {
        owner
            .executor
            .send_to_owner(&fork.agent_id, fingerprint, send)
    };
    let length = agent_oplog_length(deps, &context, &fork).await?;

    assert_eq!(
        send(delivery(known)).await?,
        SendOutcome::AlreadyAccepted,
        "the fork answers the delivery that its source stored"
    );
    for fresh in [
        delivery(InvocationId(uuid::Uuid::new_v4())),
        promise_value(5),
    ] {
        let refusal = send(fresh)
            .await
            .expect_err("a never-live fork must not accept a fresh send");
        assert!(
            matches!(&refusal, WorkerExecutorError::AgentNeverLive { agent_id } if *agent_id == fork.agent_id),
            "unexpected refusal: {refusal:#}"
        );
    }

    assert_eq!(agent_oplog_length(deps, &context, &fork).await?, length);
    let status = owner.executor.attached_agent_status(&fork.agent_id).await?;
    assert_eq!(status.webhooks[&WEBHOOK].state, WebhookState::Open);
    assert_eq!(status.promises[&PROMISE].state, PromiseState::Open);
    Ok(())
}

#[test]
#[timeout("4m")]
async fn a_promise_send_that_meets_the_deletion_of_its_owner_is_refused_or_accepted(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_worker_executor::services::HasOplog;
    use golem_worker_executor::services::oplog::OplogOps;

    let context = TestContext::new(last_unique_id);
    let owner = Owner::create(
        deps,
        &context,
        host_api_tests,
        "deleted-during-send-owner",
        external_payloads(&Arc::new(PayloadBlobs::default())),
    )
    .await?;
    let worker = owner
        .executor
        .active_agent(&owner.id)
        .await
        .expect("the owner is loaded")
        .primary();
    let OplogPayload::External {
        payload_id,
        md5_hash,
        ..
    } = HasOplog::oplog(worker.as_ref())
        .upload_payload(&SchemaGraph::anonymous(SchemaType::u64()))
        .await
        .map_err(anyhow::Error::msg)?
    else {
        panic!("the schema of the promise is not an external payload");
    };
    drop(worker);
    // Without the cached schema, the send downloads it.
    let promise = PROMISE + 1;
    owner
        .executor
        .add_and_commit_oplog_entry(
            &owner.id.agent_id,
            OplogEntry::promise_created(
                promise,
                OplogPayload::External {
                    payload_id: payload_id.clone(),
                    md5_hash,
                    cached: None,
                },
                InvocationId(uuid::Uuid::new_v4()),
                None,
            ),
        )
        .await?;
    let (schema_read, release) = owner
        .executor
        .gate_next_oplog_payload_read(&owner.id.agent_id, payload_id);

    let (sent, deleted) = tokio::join!(
        owner.send(OwnerSend::PromiseValue {
            number: promise,
            value: SchemaValue::U64(7),
        }),
        async {
            within(WAIT, "the schema read of the send", schema_read).await??;
            owner.executor.delete_worker(&owner.id).await?;
            drop(release);
            anyhow::Ok(())
        }
    );
    deleted?;

    match sent {
        Ok(SendOutcome::Accepted) | Err(_) => {}
        Ok(outcome) => panic!("unexpected answer to the send: {outcome:?}"),
    }
    owner
        .executor
        .start_agent(&owner.component.id, owner.agent.clone())
        .await?;
    Ok(())
}

/// Whether the stored oplog of the owner holds a `Suspend` entry after `index`.
async fn suspended_after(owner: &Owner, index: OplogIndex) -> bool {
    owner
        .executor
        .stored_oplog(&owner.id.agent_id)
        .await
        .iter()
        .zip(1..)
        .any(|(entry, position)| {
            matches!(entry, OplogEntry::Suspend { .. }) && OplogIndex::from_u64(position) > index
        })
}

/// Makes the owner await a guest promise, and waits until it is suspended and unloaded.
async fn suspend_on_a_guest_promise(owner: &Owner) -> anyhow::Result<()> {
    let awaited = owner
        .executor
        .invoke_and_await_agent(
            &owner.component,
            &owner.agent,
            "create_promise",
            data_value!(),
        )
        .await?
        .into_return_value()
        .expect("create_promise returns an id");
    owner
        .executor
        .invoke_agent_with_key(
            &owner.component,
            &owner.agent,
            &IdempotencyKey::fresh(),
            "await_promise",
            crate::raw_params(vec![awaited]),
        )
        .await?;
    owner
        .executor
        .wait_for_status(&owner.id, AgentStatus::Suspended, WAIT)
        .await?;
    poll_until(
        WAIT,
        Duration::from_millis(25),
        "the suspended owner to unload",
        || async {
            Ok(if owner.executor.worker_is_loaded(&owner.id).await {
                Err("loaded".to_string())
            } else {
                Ok(())
            })
        },
    )
    .await?;
    assert_eq!(owner.status().await?.status, AgentStatus::Suspended);
    Ok(())
}

/// Waits until recovery runs the owner again: its guest promise is still open, so it suspends
/// again after the promise value.
async fn wait_until_suspended_after(owner: &Owner, value_index: OplogIndex) -> anyhow::Result<()> {
    poll_until(
        WAIT,
        Duration::from_millis(100),
        "the recovery to run the owner again",
        || async {
            Ok(if suspended_after(owner, value_index).await {
                Ok(())
            } else {
                Err("no Suspend after the promise value".to_string())
            })
        },
    )
    .await
}

/// The owner suspends while it awaits a guest promise. Its promise value is committed without the
/// start that a send requests, as after a crash between the commit and the start.
#[test]
#[timeout("4m")]
async fn recovery_starts_a_suspended_owner_whose_promise_value_lost_its_start(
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
        "suspended-owner",
        TestExecutorOverrides::default(),
    )
    .await?;
    suspend_on_a_guest_promise(&owner).await?;
    let value_index = owner
        .executor
        .add_and_commit_oplog_entry(
            &owner.id.agent_id,
            OplogEntry::promise_completed(
                PROMISE,
                OplogPayload::Inline(Box::new(TypedSchemaValue::new(
                    SchemaGraph::anonymous(SchemaType::u64()),
                    SchemaValue::U64(17),
                ))),
            ),
        )
        .await?;
    assert_eq!(
        owner
            .status()
            .await?
            .finished_targets
            .get(PROMISE)
            .map(|record| record.finished_at),
        Some(value_index)
    );

    let owner = owner.restart(deps, &context).await?;

    wait_until_suspended_after(&owner, value_index).await?;
    assert_eq!(
        owner.stored_promise_values().await,
        vec![SchemaValue::U64(17)]
    );
    Ok(())
}

/// The owner suspends while it awaits a guest promise, and its promise value comes through the
/// send path. The executor stops while the recovery index write that follows the commit waits,
/// and the write is lost, as after a crash between the commit and the publication of the status.
#[test]
#[timeout("4m")]
async fn recovery_starts_a_suspended_owner_whose_send_lost_the_index_write_after_its_commit(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let faults = KeyValueStorageFaults::default();
    let owner = Owner::create(
        deps,
        &context,
        host_api_tests,
        "index-write-lost-owner",
        TestExecutorOverrides {
            wrap_key_value_storage: Some(Arc::new({
                let faults = faults.clone();
                move |inner| Arc::new(FaultInjectingKeyValueStorage::new(inner, faults.clone()))
            })),
            ..Default::default()
        },
    )
    .await?;
    suspend_on_a_guest_promise(&owner).await?;

    // The publication of a status that the recovery index must track adds the owner with the
    // write labelled `add`. The write waits until the executor stops, and then it is lost.
    let index_write = faults.gate_next_lose("add");
    let send = owner.send(promise_value(17));
    within(WAIT, "the index write after the commit", async {
        tokio::select! {
            outcome = send => Err(anyhow::anyhow!(
                "the send answered before the index write: {outcome:?}"
            )),
            () = index_write.entered() => Ok(()),
        }
    })
    .await??;
    let value_index = owner
        .stored_promise_value_index()
        .await
        .expect("the commit stored the value");

    let owner = owner
        .restart_after_stop(deps, &context, || index_write.release())
        .await?;

    wait_until_suspended_after(&owner, value_index).await?;
    assert_eq!(
        owner.stored_promise_values().await,
        vec![SchemaValue::U64(17)]
    );
    Ok(())
}

/// [`external_payloads`], with the key-value storage wrapped by `faults`.
fn external_payloads_with_faults(
    blobs: &Arc<PayloadBlobs>,
    faults: &KeyValueStorageFaults,
) -> TestExecutorOverrides {
    TestExecutorOverrides {
        wrap_key_value_storage: Some(Arc::new({
            let faults = faults.clone();
            move |inner| Arc::new(FaultInjectingKeyValueStorage::new(inner, faults.clone()))
        })),
        ..external_payloads(blobs)
    }
}

/// The send that makes the recovery index track its owner adds the owner with the write
/// labelled `add_before_commit`, before the append. When that write fails, nothing stored the
/// send.
const RECOVERY_INDEX_WRITE: &str = "add_before_commit";

/// The idle owner has no work, so a delivery makes the recovery index track it. The recovery
/// index write fails before the append, so the send deletes the request it uploaded.
#[test]
#[timeout("4m")]
async fn a_delivery_whose_recovery_index_write_fails_deletes_its_request(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let blobs = Arc::new(PayloadBlobs::default());
    let faults = KeyValueStorageFaults::default();
    let owner = Owner::create(
        deps,
        &context,
        host_api_tests,
        "failed-index-write-delivery-owner",
        external_payloads_with_faults(&blobs, &faults),
    )
    .await?;
    let uploads = blobs.uploads(&owner.id.agent_id).len();
    let stored = blobs.stored(&owner.id.agent_id);
    let length = agent_oplog_length(deps, &context, &owner.id).await?;

    faults.fail(
        RECOVERY_INDEX_WRITE,
        1,
        KeyValueStorageError::other("recovery index outage"),
    );
    let sent = owner
        .send(delivery(InvocationId(uuid::Uuid::new_v4())))
        .await;

    assert!(
        matches!(sent, Err(WorkerExecutorError::Runtime { .. })),
        "the failed recovery index write fails the send: {sent:?}"
    );
    assert_eq!(faults.calls(RECOVERY_INDEX_WRITE), 1);
    assert_eq!(
        blobs.uploads(&owner.id.agent_id).len(),
        uploads + 1,
        "the delivery uploaded its request"
    );
    assert_eq!(
        blobs.stored(&owner.id.agent_id),
        stored,
        "the failed send deleted its request"
    );
    assert_eq!(agent_oplog_length(deps, &context, &owner.id).await?, length);
    Ok(())
}

/// The owner suspends while it awaits a guest promise and has no other work, so a promise value
/// makes the recovery index track it. The recovery index write fails before the append, so the
/// send deletes the value it uploaded.
#[test]
#[timeout("4m")]
async fn a_promise_value_whose_recovery_index_write_fails_deletes_its_value(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let blobs = Arc::new(PayloadBlobs::default());
    let faults = KeyValueStorageFaults::default();
    let owner = Owner::create(
        deps,
        &context,
        host_api_tests,
        "failed-index-write-promise-owner",
        external_payloads_with_faults(&blobs, &faults),
    )
    .await?;
    suspend_on_a_guest_promise(&owner).await?;
    let uploads = blobs.uploads(&owner.id.agent_id).len();
    let stored = blobs.stored(&owner.id.agent_id);
    let length = agent_oplog_length(deps, &context, &owner.id).await?;

    faults.fail(
        RECOVERY_INDEX_WRITE,
        1,
        KeyValueStorageError::other("recovery index outage"),
    );
    let sent = owner.send(promise_value(17)).await;

    assert!(
        matches!(sent, Err(WorkerExecutorError::Runtime { .. })),
        "the failed recovery index write fails the send: {sent:?}"
    );
    assert_eq!(faults.calls(RECOVERY_INDEX_WRITE), 1);
    assert_eq!(
        blobs.uploads(&owner.id.agent_id).len(),
        uploads + 1,
        "the promise send uploaded its value"
    );
    assert_eq!(
        blobs.stored(&owner.id.agent_id),
        stored,
        "the failed send deleted its value"
    );
    assert_eq!(agent_oplog_length(deps, &context, &owner.id).await?, length);
    Ok(())
}

#[test]
#[timeout("4m")]
async fn a_promise_value_sent_again_keeps_the_first_value_and_requests_the_start(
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
        "promise-sent-again-owner",
        TestExecutorOverrides::default(),
    )
    .await?;
    assert_eq!(owner.send(promise_value(17)).await?, SendOutcome::Accepted);
    let owner = owner.restart(deps, &context).await?;
    assert!(
        !owner.executor.worker_is_cached(&owner.id).await,
        "the owner sleeps"
    );
    let (woken, release) = owner
        .executor
        .gate_next_prepared_instance(&owner.id.agent_id);

    assert_eq!(
        owner.send(promise_value(99)).await?,
        SendOutcome::Refused(SendRefusal::PromiseAlreadySent)
    );

    within(WAIT, "the start of the owner", woken).await??;
    assert_eq!(
        owner.stored_promise_values().await,
        vec![SchemaValue::U64(17)],
        "the first value stays"
    );
    drop(release);
    Ok(())
}

/// The status keeps two finished webhooks and promises. A send to an older one is answered from
/// the webhook and promise index, which the executor rebuilds from the oplog after a restart.
#[test]
#[timeout("4m")]
async fn a_send_to_an_evicted_webhook_or_promise_is_answered_from_the_index(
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
        "owner-with-evicted-targets",
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config
                    .invocation_results
                    .finished_webhooks_and_promises_capacity = 2;
            })),
            ..Default::default()
        },
    )
    .await?;
    let promise = |number| {
        OplogEntry::promise_created(
            number,
            OplogPayload::Inline(Box::new(SchemaGraph::anonymous(SchemaType::u64()))),
            InvocationId(uuid::Uuid::new_v4()),
            None,
        )
    };
    let webhook = |number| {
        OplogEntry::webhook_created(
            number,
            WebhookKind::Multishot,
            Box::new(WebhookOptions {
                methods: vec!["POST".to_string()],
                max_body_bytes: 1024,
                buffered_count: 4,
            }),
            None,
        )
    };
    let value = |number| {
        OplogEntry::promise_completed(
            number,
            OplogPayload::Inline(Box::new(TypedSchemaValue::new(
                SchemaGraph::anonymous(SchemaType::u64()),
                SchemaValue::U64(number),
            ))),
        )
    };
    // Promises 2 to 5 and webhooks 6 to 8 finish in turns, so only webhook 8 and promise 5 stay
    // in the status.
    let mut history = vec![
        promise(2),
        promise(3),
        promise(4),
        promise(5),
        webhook(6),
        webhook(7),
        webhook(8),
    ];
    for (promise_number, webhook_number) in [(2, 6), (3, 7), (4, 8)] {
        history.push(value(promise_number));
        history.push(OplogEntry::webhook_closed(webhook_number));
    }
    history.push(value(5));
    for entry in history {
        owner
            .executor
            .add_and_commit_oplog_entry(&owner.id.agent_id, entry)
            .await?;
    }

    let owner = owner.restart(deps, &context).await?;

    let status = owner.status().await?;
    assert_eq!(
        status
            .finished_targets
            .iter()
            .map(|record| record.number)
            .collect::<Vec<_>>(),
        vec![8, 5]
    );
    assert!(status.finished_targets.evicted());
    assert_eq!(status.next_webhook_or_promise_number, Some(9));
    let send_to_webhook = |webhook_number| OwnerSend::WebhookDelivery {
        invocation_id: InvocationId(uuid::Uuid::new_v4()),
        webhook_number,
        request: request(),
        caller: Caller::anonymous(),
    };
    let send_to_promise = |number| OwnerSend::PromiseValue {
        number,
        value: SchemaValue::U64(99),
    };
    assert_eq!(
        owner.send(send_to_promise(2)).await?,
        SendOutcome::Refused(SendRefusal::PromiseAlreadySent)
    );
    assert_eq!(
        owner.send(send_to_webhook(6)).await?,
        SendOutcome::Refused(SendRefusal::WebhookNotOpen(WebhookState::Closed))
    );
    assert_eq!(
        owner.send(send_to_webhook(3)).await?,
        SendOutcome::Refused(SendRefusal::UnknownWebhook),
        "a promise number names no webhook"
    );
    assert_eq!(
        owner.send(send_to_promise(9)).await?,
        SendOutcome::Refused(SendRefusal::UnknownPromise),
        "the owner never gave out the number"
    );
    Ok(())
}

/// A revert drops the start of the only delivery of a one-shot webhook, so the fold finishes the
/// webhook as used at that start, and the delivery never runs. A new delivery gets the same
/// refusal from the status, from the index after a promise value evicts the webhook from a recent
/// set of one, and from the index that the executor rebuilds from the oplog.
#[test]
#[timeout("4m")]
async fn a_used_webhook_whose_delivery_start_was_reverted_keeps_its_refusal_after_eviction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_common::model::card::{InvocationWalletPin, WalletVersionToken};
    use golem_common::model::invocation_context::TraceId;
    use golem_common::model::regions::OplogRegion;
    use golem_common::model::{InvocationRequestOperation, Timestamp};
    use golem_worker_executor::storage::keyvalue::{KeyValueStorage, KeyValueStorageNamespace};

    const USED: u64 = 2;

    let context = TestContext::new(last_unique_id);
    let storage = Arc::new(Mutex::new(None::<Arc<dyn KeyValueStorage + Send + Sync>>));
    let owner = Owner::create(
        deps,
        &context,
        host_api_tests,
        "owner-with-a-reverted-delivery-start",
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config
                    .invocation_results
                    .finished_webhooks_and_promises_capacity = 1;
            })),
            wrap_key_value_storage: Some(Arc::new({
                let storage = storage.clone();
                move |inner: Arc<dyn KeyValueStorage + Send + Sync>| {
                    *storage.lock().unwrap() = Some(inner.clone());
                    inner
                }
            })),
            ..Default::default()
        },
    )
    .await?;

    let reverted = InvocationId(uuid::Uuid::new_v4());
    let operation = InvocationRequestOperation::WebhookDelivery {
        webhook_number: USED,
        request_bytes: request().size_bytes(),
    };
    let payload = OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::WebhookDelivery {
        accepted_at: Timestamp::now_utc(),
        request: Box::new(request()),
        caller: Caller::anonymous(),
    }));
    let commit = |entry| {
        owner
            .executor
            .commit_oplog_entry_bypassing_worker_status(&owner.id.agent_id, entry)
    };
    commit(OplogEntry::webhook_created(
        USED,
        WebhookKind::OneShot,
        Box::new(WebhookOptions {
            methods: vec!["POST".to_string()],
            max_body_bytes: 1024,
            buffered_count: 1,
        }),
        None,
    ))
    .await?;
    commit(OplogEntry::pending_agent_invocation(
        None,
        reverted,
        Box::new(operation.clone()),
        payload.clone(),
        TraceId::generate(),
        Vec::new(),
        Vec::new(),
        Box::default(),
        false,
        None,
    ))
    .await?;
    let started_at = commit(OplogEntry::AgentInvocationStarted {
        ancestors: Default::default(),
        timestamp: Timestamp::now_utc(),
        invocation_id: reverted,
        operation: Box::new(operation),
        payload,
        trace_id: TraceId::generate(),
        trace_states: Vec::new(),
        invocation_context: Vec::new(),
        wallet_pin: Box::new(InvocationWalletPin {
            wallet_token: WalletVersionToken {
                wallet_id_hash: [0; 32],
                generation: 0,
            },
            pinned_card_ids: Vec::new(),
            scope_card_id: None,
        }),
    })
    .await?;
    commit(OplogEntry::revert(
        OplogRegion::from_index_range(started_at..=started_at),
        owner.component.revision,
        Box::new(Caller::anonymous()),
    ))
    .await?;

    let owner = owner.restart(deps, &context).await?;
    let new_delivery = || OwnerSend::WebhookDelivery {
        invocation_id: InvocationId(uuid::Uuid::new_v4()),
        webhook_number: USED,
        request: request(),
        caller: Caller::anonymous(),
    };
    let used = SendOutcome::Refused(SendRefusal::WebhookNotOpen(WebhookState::Used));

    assert_eq!(
        owner.send(new_delivery()).await?,
        used,
        "the status answers"
    );
    let status = owner.status().await?;
    let record = status
        .finished_targets
        .get(USED)
        .expect("the status keeps the used webhook in its recent set");
    assert_eq!(record.finished_at, started_at);
    assert!(
        matches!(&record.target, FinishedTarget::Webhook(webhook) if webhook.state == WebhookState::Used)
    );
    assert!(!status.finished_targets.evicted());

    assert_eq!(owner.send(promise_value(17)).await?, SendOutcome::Accepted);
    let status = owner.status().await?;
    assert!(
        status.finished_targets.get(USED).is_none() && status.finished_targets.evicted(),
        "the sent promise evicts the used webhook from the recent set"
    );

    assert_eq!(
        owner.send(new_delivery()).await?,
        used,
        "the index answers after the eviction"
    );

    let storage = storage
        .lock()
        .unwrap()
        .clone()
        .expect("the executor uses the wrapped key-value storage");
    let namespace = KeyValueStorageNamespace::AgentWebhookAndPromiseIndex {
        owned_agent_id: owner.id.clone(),
        fingerprint: owner.fingerprint,
    };
    let fields = storage
        .keys(
            "test",
            "remove_webhook_and_promise_index",
            namespace.clone(),
        )
        .await?;
    assert!(
        !fields.is_empty(),
        "the lookup after the eviction built the index"
    );
    storage
        .del_many(
            "test",
            "remove_webhook_and_promise_index",
            namespace,
            fields.into(),
        )
        .await?;

    assert_eq!(
        owner.send(new_delivery()).await?,
        used,
        "the index that the executor rebuilds from the oplog answers"
    );
    Ok(())
}
