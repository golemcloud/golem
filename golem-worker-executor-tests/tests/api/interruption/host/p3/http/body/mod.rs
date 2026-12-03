mod history;
mod peer;

use super::*;
use anyhow::{Context as _, ensure};
use golem_common::model::InterruptKind;
use golem_common::model::agent::AgentMode;
use golem_common::model::oplog::{OplogEntry, OplogErrorKind};
use golem_test_framework::dsl::{AgentResult, GATE_TIMEOUT, spin_until, within};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::golem_config::{HttpClientConfig, HttpClientEnabledConfig};
use golem_worker_executor::services::resource_limits::AtomicResourceEntry;
use test_r::test;
use tokio::sync::broadcast;

use crate::api::interruption::support::{
    ACCRUAL_SETTLE, OPEN_CALL_TIMEOUT, QUIET_WINDOW, QuotaHarness, QuotaSetup, QuotaTarget,
    Resource, check_accounting, ensure_closed_window_stops_accruing, ensure_ephemeral_stop_error,
    settle_stops, stop_when_idle, wait_unloaded,
};
use history::{PendingBody, assert_invocation, pending_body, recovered_body};
use peer::{Peer, Request};

const METHOD: &str = "get_for_quota_wait";

macro_rules! pending_case {
    ($name:ident, Storage, $mode:ident) => {
        pending_case!(#[ignore = "requires the privileged managed XFS test runner"] $name, Storage, $mode);
    };
    ($(#[$attr:meta])* $name:ident, $resource:ident, $mode:ident) => {
        $(#[$attr])*
        #[test]
        #[timeout("2m")]
        async fn $name(
            last_unique_id: &LastUniqueId,
            deps: &WorkerExecutorTestDependencies,
            #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
            _tracing: &Tracing,
        ) -> anyhow::Result<()> {
            pending_response_body(
                last_unique_id,
                deps,
                http_tests,
                Resource::$resource,
                AgentMode::$mode,
            )
            .await
        }
    };
}

pending_case!(durable_p3_http_body_memory_quota, Memory, Durable);
pending_case!(ephemeral_p3_http_body_memory_quota, Memory, Ephemeral);
pending_case!(durable_p3_http_body_compute_quota_prepaid, Compute, Durable);
pending_case!(
    ephemeral_p3_http_body_compute_quota_prepaid,
    Compute,
    Ephemeral
);
#[cfg(target_os = "linux")]
mod storage {
    use super::*;
    use test_r::test;

    pending_case!(
        durable_p3_http_body_managed_xfs_storage_quota,
        Storage,
        Durable
    );
    pending_case!(
        ephemeral_p3_http_body_managed_xfs_storage_quota,
        Storage,
        Ephemeral
    );
}

/// A P3 HTTP response body whose first byte the guest consumed, with the next chunk read open,
/// while a monthly quota stop arrives.
struct PendingResponseBody {
    quota: QuotaHarness,
    component: ComponentDto,
    name: ParsedAgentKey,
    key: IdempotencyKey,
    stored_key: InvocationId,
    target: QuotaTarget,
    peer: Peer,
    invocation: JoinHandle<anyhow::Result<AgentResult>>,
    admitted_revision: u64,
}

/// The state when the first chunk is committed and delivered, and the next chunk read and
/// its consume-body parent are open.
struct OpenBody {
    first: Request,
    original: PendingBody,
    committed_prefix: Vec<OplogEntry>,
    raw: broadcast::Receiver<InterruptKind>,
    account: Arc<AtomicResourceEntry>,
}

async fn pending_response_body(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    http_tests: &PrecompiledComponent,
    resource: Resource,
    mode: AgentMode,
) -> anyhow::Result<()> {
    let quota = QuotaSetup::managed(resource)
        .configure(|config| {
            config.http_client = HttpClientConfig::Enabled(HttpClientEnabledConfig {
                max_idle_per_host: 1,
                max_connections_per_host: 1,
                max_total_connections: 1,
                ..Default::default()
            });
        })
        .start(deps, last_unique_id)
        .await?;
    let component = quota.store(http_tests).await?;
    let seed = quota
        .seed_agent(&component, agent_key!("HttpClient2"))
        .await?;
    stop_when_idle(&seed, "seed permit release").await?;
    // Refund the seed Store before the target borrows the full account budget.
    if resource == Resource::Compute {
        quota.limits.run_batch_for_test().await;
    }
    let durable = mode == AgentMode::Durable;
    let name = if durable {
        agent_key!("HttpClient4")
    } else {
        agent_key!("EphemeralHttpClient4")
    };
    let key = IdempotencyKey::fresh();
    let target = quota
        .suspended_target(&seed, &component, &name, durable, &key, METHOD)
        .await?;
    let stored_key = quota
        .executor
        .external_invocation_key(&target.id, &key, METHOD)
        .await?;
    let admitted_revision = quota.registry.current_limits().monthly_policy_revision;
    let peer = Peer::start().await?;
    let invocation = tokio::spawn({
        let executor = quota.executor.clone();
        let component = component.clone();
        let name = name.clone();
        let key = key.clone();
        let url = peer.url.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(&component, &name, &key, METHOD, data_value!(url))
                .await
        }
    });
    let mut scenario = PendingResponseBody {
        quota,
        component,
        name,
        key,
        stored_key,
        target,
        peer,
        invocation,
        admitted_revision,
    };

    let result = scenario.run().await;
    let PendingResponseBody {
        quota,
        target,
        mut peer,
        mut invocation,
        ..
    } = scenario;
    // Stop and join the peer independently, including failure cleanup of every socket handler.
    let cleanup = peer.finish().await;
    if result.is_err() {
        target.abandon(&quota.executor, &mut invocation).await;
    }
    drop((peer, target, seed));
    drop(quota);
    result.and(cleanup)
}

impl PendingResponseBody {
    async fn run(&mut self) -> anyhow::Result<()> {
        let open = self.reach_open_body().await?;
        let original = open.original;
        let committed_prefix = open.committed_prefix.clone();
        let first_key = self.stop_on_quota(open).await?;
        self.check_settled_accounting(original).await?;

        let durable = self.target.durable();
        if durable {
            let repaired_pending = self
                .recover(&first_key, original, &committed_prefix)
                .await?;
            self.replay_completed_history(&first_key, original, repaired_pending)
                .await?;
        } else {
            self.probe_pool_slot(&first_key, original).await?;
        }
        // The accept loop remains active to reject extra network attempts after completion.
        tokio::time::sleep(QUIET_WINDOW).await;
        self.peer
            .assert_counts(if durable { 3 } else { 2 }, if durable { 2 } else { 1 }, 1)?;
        Ok(())
    }

    /// Runs the guest until the peer sent the headers and one byte, the first chunk is
    /// committed and delivered, and the next chunk read and its parent are open.
    async fn reach_open_body(&mut self) -> anyhow::Result<OpenBody> {
        let first = self.peer.request().await?;
        ensure!(first.number == 1);
        ensure!(first.range.is_none());
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let stored_key = &self.stored_key;
        let original = spin_until(
            OPEN_CALL_TIMEOUT,
            "committed delivered first chunk and open next child under unfinished method",
            move || async move {
                let entries = executor.committed_oplog(owned).await?;
                if let Some(pending) = pending_body(&entries, stored_key)? {
                    ensure!(
                        count_agent_invocation_pair_since(&entries, OplogIndex::INITIAL) == (2, 1)
                    );
                    info!(
                        ?entries,
                        ?pending,
                        "Committed first chunk delivered; next child and consume-body parent open"
                    );
                    return Ok(Ok(pending));
                }
                Ok(Err("no pending body yet".to_string()))
            },
        )
        .await?;
        let committed_prefix = executor.stored_oplog(&self.target.id).await;
        let raw = self.target.worker.raw_interrupt_for_test();
        let account = self
            .quota
            .limits
            .initialize_account(self.quota.context.account_id)
            .await?;
        self.peer.assert_counts(1, 0, 0)?;
        ensure!(self.target.worker.is_loaded().await);
        ensure!(!self.invocation.is_finished());
        info!(
            resource = ?self.quota.resource, mode = ?self.target.mode, key = %self.key,
            id = ?self.target.id, ?original, http_key = %first.idempotency_key, requests = 1,
            "Peer sent headers and one byte; committed delivered chunk; next read and parent open; peer holds remaining bytes and EOF"
        );
        Ok(OpenBody {
            first,
            original,
            committed_prefix,
            raw,
            account,
        })
    }

    /// Exhausts the quota and checks that the stop closed the partial body, unloaded the
    /// worker and kept the parent and next child open. Returns the HTTP idempotency key of the
    /// first request.
    async fn stop_on_quota(&mut self, open: OpenBody) -> anyhow::Result<String> {
        let OpenBody {
            first,
            original,
            mut raw,
            account,
            ..
        } = open;
        let resource = self.quota.resource;
        let mode = self.target.mode;
        let durable = self.target.durable();
        let policy = self.quota.policy.clone();
        let worker = self.target.worker.clone();

        ensure!(!self.invocation.is_finished());
        self.peer.assert_counts(1, 0, 0)?;
        if resource == Resource::Storage {
            allocate_storage_with_billing_refresh(
                &self.target.owned,
                &self.quota.limits,
                &self.quota.registry,
                &policy,
                durable,
            )
            .await?;
        }
        let mut exhausted = policy;
        match resource {
            Resource::Memory => exhausted.available_memory_gb_seconds = 0,
            Resource::Compute => exhausted.available_fuel = 0,
            Resource::Storage if durable => exhausted.available_durable_storage_byte_seconds = 0,
            Resource::Storage => exhausted.available_ephemeral_storage_byte_seconds = 0,
        }
        let refresh = Some(self.quota.set_policy(exhausted).await?);
        let signal = within(GATE_TIMEOUT, "suspend signal", raw.recv()).await??;
        ensure!(matches!(signal, InterruptKind::Suspend(_)));
        ensure!(
            worker.selected_owner_failure_for_test().await
                == Some(ToolOwnerFailureMetadata::Lifecycle)
        );
        if resource == Resource::Storage {
            let other = if durable {
                AgentMode::Ephemeral
            } else {
                AgentMode::Durable
            };
            ensure!(!account.monthly_capacity_is_exhausted_for_test(other));
        }
        // Keep the remaining bytes and EOF withheld until physical unload.
        self.peer.first_closed().await?;
        let invocation = &self.invocation;
        let unloading = &worker;
        spin_until(
            GATE_TIMEOUT,
            "physical window closure",
            move || async move {
                Ok(if unloading.is_loaded().await {
                    Err(format!("invocation_finished={}", invocation.is_finished()))
                } else {
                    Ok(())
                })
            },
        )
        .await?;
        self.target.settle_stops().await?;
        if let Some(refresh) = refresh {
            refresh.await?;
        }
        let Request {
            idempotency_key: first_key,
            finish_body,
            ..
        } = first;
        drop(finish_body);

        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let stopped = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        assert_invocation(&stopped, &self.stored_key, 0)?;
        ensure!(
            pending_body(&stopped, &self.stored_key)? == Some(original),
            "stop changed the retained body prefix: {stopped:#?}"
        );
        self.peer.assert_counts(1, 0, 1)?;
        let history = self.target.raw_history().await?;
        for entry in history.entries.values() {
            match entry {
                OplogEntry::Error {
                    kind,
                    entity_parent_start_index,
                    ..
                } => {
                    ensure!(
                        *kind == OplogErrorKind::Invocation && entity_parent_start_index.is_none(),
                        "primary invocation error, not recovery: {entry:?}"
                    );
                }
                OplogEntry::Interrupted { .. } | OplogEntry::Exited { .. } => {
                    anyhow::bail!("unexpected lifecycle terminal: {entry:?}");
                }
                _ => {}
            }
        }
        let errors = history.errors();
        let suspends = history.suspends();
        if durable {
            ensure!(errors.is_empty(), "{errors:?}");
            ensure!(suspends == 1);
            ensure!(count_agent_invocation_pair_since(&stopped, OplogIndex::INITIAL) == (2, 1));
            ensure!(!self.invocation.is_finished());
        } else {
            ensure!(suspends == 0);
            ensure_ephemeral_stop_error(resource, &errors)?;
            ensure!(
                within(
                    GATE_TIMEOUT,
                    "ephemeral invocation failure",
                    &mut self.invocation
                )
                .await??
                .is_err()
            );
        }
        executor
            .wait_for_status(
                owned,
                if durable {
                    AgentStatus::Suspended
                } else {
                    AgentStatus::Failed
                },
                GATE_TIMEOUT,
            )
            .await?;
        ensure!(count_agent_invocation_pair_since(&stopped, OplogIndex::INITIAL) == (2, 1));
        info!(
            ?resource,
            ?mode,
            ?errors,
            suspends,
            "HTTP stop retained one unfinished method with mode-specific lifecycle outcome"
        );
        Ok(first_key)
    }

    /// The closed window is charged at the admitted revision and stops accruing.
    async fn check_settled_accounting(&self, original: PendingBody) -> anyhow::Result<()> {
        let quota = &self.quota;
        let resource = quota.resource;
        let mode = self.target.mode;
        flush_stopped_usage(&quota.limits, &quota.registry, resource).await?;
        let settled = quota.registry.applied_updates();
        check_accounting(
            &settled,
            resource,
            self.target.durable(),
            self.admitted_revision + u64::from(resource == Resource::Storage),
            quota.policy.period,
        )?;
        info!(
            ?resource,
            ?mode,
            ?settled,
            "HTTP stopped execution window settlement"
        );
        let settled_count = settled.len();
        tokio::time::sleep(ACCRUAL_SETTLE).await;
        quota.limits.run_batch_for_test().await;
        if resource == Resource::Storage {
            assert_storage_deleted(&self.target.owned)?;
        }
        // Idle policy refreshes may still emit updates, but cannot charge a closed window.
        ensure_closed_window_stops_accruing(&quota.registry.applied_updates()[settled_count..])?;
        info!(
            ?resource,
            ?mode,
            ?original,
            requests = 1,
            "Monthly stop closed partial HTTP body without remaining bytes; parent and next child remain open"
        );
        Ok(())
    }

    /// Grants the quota and resumes the durable worker; the body is reissued from the next
    /// byte under the original Starts and the method finishes once. Returns the pending body
    /// after the reissue.
    async fn recover(
        &mut self,
        first_key: &str,
        original: PendingBody,
        committed_prefix: &[OplogEntry],
    ) -> anyhow::Result<PendingBody> {
        let mut grant = self.quota.policy.clone();
        if self.quota.resource == Resource::Storage {
            grant.available_durable_storage_byte_seconds = u64::MAX;
        }
        self.quota
            .grant_and_resume(grant, &self.target.owned)
            .await?;
        let second = self.peer.request().await?;
        ensure!(second.number == 2);
        ensure!(second.idempotency_key == first_key);
        ensure!(second.range.as_deref() == Some("bytes=1-"));
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let stored_key = &self.stored_key;
        let repaired_pending = spin_until(
            OPEN_CALL_TIMEOUT,
            "original body parent and chunk identities after reissue",
            move || async move {
                let entries = executor.committed_oplog(owned).await?;
                if let Some(pending) = history::retained_pending(&entries, stored_key, original)? {
                    ensure!(
                        count_agent_invocation_pair_since(&entries, OplogIndex::INITIAL) == (2, 1)
                    );
                    info!(
                        ?entries,
                        ?pending,
                        "Body repair retains the original parent and chunk Starts"
                    );
                    return Ok(Ok(pending));
                }
                Ok(Err("no retained pending body yet".to_string()))
            },
        )
        .await?;
        self.peer.assert_counts(2, 0, 1)?;
        second
            .finish_body
            .send(())
            .map_err(|_| anyhow::anyhow!("reissued HTTP body gate closed"))?;
        let resumed = within(
            HTTP_CALL_TIMEOUT,
            "retained HTTP body invocation and mandatory finalization",
            &mut self.invocation,
        )
        .await???;
        ensure!(
            resumed.into_typed::<Result<String, String>>()? == Ok("200 hello-body".to_string())
        );
        let recovered = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        let raw_recovered = executor.stored_oplog(&self.target.id).await;
        ensure!(raw_recovered.len() >= committed_prefix.len());
        ensure!(
            &raw_recovered[..committed_prefix.len()] == committed_prefix,
            "complete committed prefix must survive body repair"
        );
        info!(
            ?recovered,
            "HTTP body recovery oplog after mandatory finalization"
        );
        recovered_body(&recovered, &self.stored_key, original, repaired_pending)?;
        assert_invocation(&recovered, &self.stored_key, 1)?;
        ensure!(count_agent_invocation_pair_since(&recovered, OplogIndex::INITIAL) == (2, 2));
        let cached = executor
            .invoke_and_await_agent_with_key(
                &self.component,
                &self.name,
                &self.key,
                METHOD,
                data_value!(self.peer.url.clone()),
            )
            .await?;
        ensure!(cached.into_typed::<Result<String, String>>()? == Ok("200 hello-body".to_string()));
        self.peer.assert_counts(2, 1, 1)?;
        info!(resource = ?self.quota.resource, key = %self.key, ?original, ?repaired_pending, requests = 2,
            "Retained method finished once with one body; stable HTTP key across two external requests, not external exactly-once");
        Ok(repaired_pending)
    }

    /// Idle eviction forces the completed body history through a new Store offline, then a
    /// fresh invocation makes its own request.
    async fn replay_completed_history(
        &mut self,
        first_key: &str,
        original: PendingBody,
        repaired_pending: PendingBody,
    ) -> anyhow::Result<()> {
        let worker = &self.target.worker;
        stop_when_idle(worker, "idle eviction before completed HTTP body replay").await?;
        wait_unloaded(worker, "unload before completed HTTP body replay").await?;
        settle_stops(worker).await?;
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let stored = within(
            HTTP_CALL_TIMEOUT,
            "stored_send_error invocation",
            executor.invoke_and_await_agent(
                &self.component,
                &self.name,
                "stored_send_error",
                data_value!(),
            ),
        )
        .await??;
        ensure!(stored.into_typed::<String>()? == "none");
        self.peer.assert_counts(2, 1, 1)?;
        let completed_history = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        recovered_body(
            &completed_history,
            &self.stored_key,
            original,
            repaired_pending,
        )?;
        ensure!(
            count_agent_invocation_pair_since(&completed_history, OplogIndex::INITIAL) == (3, 3)
        );

        let fresh_key = IdempotencyKey::fresh();
        let stored_fresh_key = executor
            .external_invocation_key(&self.target.id, &fresh_key, METHOD)
            .await?;
        let fresh = executor.invoke_and_await_agent_with_key(
            &self.component,
            &self.name,
            &fresh_key,
            METHOD,
            data_value!(self.peer.url.clone()),
        );
        let peer = &mut self.peer;
        let response = async {
            let third = peer.request().await?;
            ensure!(third.number == 3);
            ensure!(third.range.is_none());
            ensure!(
                third.idempotency_key != first_key,
                "completed HTTP body history must not reissue a request"
            );
            third
                .finish_body
                .send(())
                .map_err(|_| anyhow::anyhow!("fresh HTTP body gate closed"))?;
            Ok::<_, anyhow::Error>(())
        };
        let (fresh, ()) = within(HTTP_CALL_TIMEOUT, "fresh HTTP invocation", async {
            tokio::try_join!(fresh, response)
        })
        .await??;
        ensure!(fresh.into_typed::<Result<String, String>>()? == Ok("200 hello-body".to_string()));
        self.peer.assert_counts(3, 2, 1)?;
        let history = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(count_agent_invocation_pair_since(&history, OplogIndex::INITIAL) == (4, 4));
        history::assert_settled_history(&history, original)?;
        assert_invocation(&history, &self.stored_key, 1)?;
        assert_invocation(&history, &stored_fresh_key, 1)?;
        ensure!(history::starts(&history, history::SEND).len() == 2);
        info!(resource = ?self.quota.resource, key = %self.key, ?original, requests = 3, "Completed body history replayed offline; fresh HTTP invocation completed");
        Ok(())
    }

    /// The failed ephemeral invocation stays terminal, and only an independent durable
    /// invocation may reuse the single HTTP pool slot.
    async fn probe_pool_slot(
        &mut self,
        first_key: &str,
        original: PendingBody,
    ) -> anyhow::Result<()> {
        let mut grant = self.quota.policy.clone();
        grant.available_durable_storage_byte_seconds = u64::MAX;
        grant.available_ephemeral_storage_byte_seconds = u64::MAX;
        self.quota.set_policy(grant).await?.await?;
        let executor = &self.quota.executor;
        ensure!(
            within(
                GATE_TIMEOUT,
                "retry of the failed ephemeral invocation",
                executor.invoke_and_await_agent_with_key(
                    &self.component,
                    &self.name,
                    &self.key,
                    METHOD,
                    data_value!(self.peer.url.clone()),
                ),
            )
            .await?
            .is_err()
        );
        self.peer.assert_counts(1, 0, 1)?;
        // Only an independent durable invocation may reuse the single HTTP pool slot.
        let probe_name = agent_key!("HttpClient4");
        let probe_key = IdempotencyKey::fresh();
        let probe = executor.invoke_and_await_agent_with_key(
            &self.component,
            &probe_name,
            &probe_key,
            METHOD,
            data_value!(self.peer.url.clone()),
        );
        let peer = &mut self.peer;
        let response = async {
            let second = peer.request().await?;
            ensure!(second.number == 2);
            ensure!(second.idempotency_key != first_key);
            ensure!(second.range.is_none());
            second
                .finish_body
                .send(())
                .map_err(|_| anyhow::anyhow!("pool probe body gate closed"))?;
            Ok::<_, anyhow::Error>(())
        };
        let (probe, ()) = within(HTTP_CALL_TIMEOUT, "pool probe invocation", async {
            tokio::try_join!(probe, response)
        })
        .await??;
        ensure!(probe.into_typed::<Result<String, String>>()? == Ok("200 hello-body".to_string()));
        let owned = &self.target.owned;
        let failed = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(pending_body(&failed, &self.stored_key)? == Some(original));
        assert_invocation(&failed, &self.stored_key, 0)?;
        ensure!(count_agent_invocation_pair_since(&failed, OplogIndex::INITIAL) == (2, 1));
        ensure!(failed.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))) == 1);
        ensure!(
            !failed
                .iter()
                .any(|entry| matches!(entry.entry, PublicOplogEntry::Suspend(_)))
        );
        executor
            .wait_for_status(owned, AgentStatus::Failed, GATE_TIMEOUT)
            .await?;
        ensure!(!self.target.worker.is_loaded().await);
        self.peer.assert_counts(2, 1, 1)?;
        info!(resource = ?self.quota.resource, key = %self.key, ?original, requests = 2, "Ephemeral HTTP body failure stayed terminal; independent durable Worker reused single pool slot");
        Ok(())
    }
}
