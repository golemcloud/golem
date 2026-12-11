use super::*;
use anyhow::{Context as _, ensure};
use golem_common::model::InterruptKind;
use golem_common::model::agent::AgentMode;
use golem_common::model::oplog::payload::types::SerializableP3HttpWriteOutcome;
use golem_common::model::oplog::public_oplog_entry::StartParams;
use golem_common::model::oplog::{
    HostRequestP3HttpRequestBodyWrite, OplogEntry, PublicDurableFunctionType,
    PublicOplogEntryWithIndex,
};
use golem_common::schema::FromSchema;
use golem_test_framework::dsl::{AgentResult, GATE_TIMEOUT, spin_until, within};
use golem_test_framework::oplog::{Calls, Count, OplogRules, OplogView, Terminals};
use golem_worker_executor::services::golem_config::{HttpClientConfig, HttpClientEnabledConfig};
use golem_worker_executor::services::resource_limits::AtomicResourceEntry;
use test_r::test;
use tokio::sync::broadcast;

use crate::api::interruption::host::http_peer::{Peer, Request};
use crate::api::interruption::support::{
    ACCRUAL_SETTLE, OPEN_CALL_TIMEOUT, QUIET_WINDOW, QuotaHarness, QuotaSetup, QuotaTarget,
    Resource, check_accounting, ensure_closed_window_stops_accruing, ensure_ephemeral_stop_error,
    settle_stops, stop_when_idle, wait_unloaded,
};

const METHOD: &str = "get_for_quota_wait";
const SEND: &str = "http::client::send";
const TRAILERS_WRITE: &str = "http::types::request::trailers-write";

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
            pending_headers(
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

pending_case!(durable_p3_http_headers_memory_quota, Memory, Durable);
pending_case!(ephemeral_p3_http_headers_memory_quota, Memory, Ephemeral);
pending_case!(
    durable_p3_http_headers_compute_quota_prepaid,
    Compute,
    Durable
);
pending_case!(
    ephemeral_p3_http_headers_compute_quota_prepaid,
    Compute,
    Ephemeral
);
#[cfg(target_os = "linux")]
mod storage {
    use super::*;
    use test_r::test;

    pending_case!(
        durable_p3_http_headers_managed_xfs_storage_quota,
        Storage,
        Durable
    );
    pending_case!(
        ephemeral_p3_http_headers_managed_xfs_storage_quota,
        Storage,
        Ephemeral
    );
}

fn send_start(
    entries: &[PublicOplogEntryWithIndex],
    terminals: usize,
) -> anyhow::Result<OplogIndex> {
    let starts: Vec<_> = entries
        .starts_of(SEND)
        .into_iter()
        .map(|entry| entry.oplog_index)
        .collect();
    ensure!(starts.len() == 1, "one send Start: {entries:#?}");
    let send = starts[0];
    for start in starts_at(entries, send) {
        ensure!(start.parent_start_index.is_none() && start.observational_owner.is_none());
        ensure!(matches!(
            start.durable_function_type,
            PublicDurableFunctionType::WriteRemote(_)
        ));
        ensure!(start.request.is_some());
    }
    OplogRules::of(entries)
        .calls(Calls::matching("the send Start", move |entry, _| {
            entry.oplog_index == send
        }))
        .each_has(Terminals::exactly(terminals))
        .calls(Calls::all().except(send))
        .each_has(Terminals::exactly(1))
        .count(
            "Cancelled, CompletionDiscarded or Revert",
            Count::exactly(0),
            |entry| {
                matches!(
                    entry,
                    PublicOplogEntry::Cancelled(_)
                        | PublicOplogEntry::CompletionDiscarded(_)
                        | PublicOplogEntry::Revert(_)
                )
            },
        )
        .ensure()?;
    let delivered = entries.call(send).deliveries.len();
    ensure!(delivered == terminals, "send delivery: {entries:#?}");
    Ok(send)
}

fn starts_at(
    entries: &[PublicOplogEntryWithIndex],
    index: OplogIndex,
) -> impl Iterator<Item = &StartParams> {
    entries
        .iter()
        .filter(move |entry| entry.oplog_index == index)
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start) => Some(start),
            _ => None,
        })
}

/// Receiving the request headers does not mean the guest has received its trailer-write acknowledgement.
fn trailer_write_delivered(entries: &[PublicOplogEntryWithIndex]) -> anyhow::Result<bool> {
    let writes = entries.starts_of(TRAILERS_WRITE);
    let [write] = writes.as_slice() else {
        ensure!(
            writes.is_empty(),
            "duplicate trailer write: {}",
            entries.describe()
        );
        return Ok(false);
    };
    let PublicOplogEntry::Start(start) = &write.entry else {
        unreachable!("starts_of selects Start entries")
    };
    let request = start
        .request
        .as_ref()
        .context("missing trailer-write request")?;
    let write_request = HostRequestP3HttpRequestBodyWrite::from_value(request.value())?;
    ensure!(
        write_request.offered == 1
            && write_request.outcome == SerializableP3HttpWriteOutcome::Completed(1),
        "unexpected trailer write: {write_request:?}"
    );
    let call = entries.call(write.oplog_index);
    ensure!(
        call.cancellations.is_empty() && call.discards.is_empty(),
        "trailer write cancelled or discarded: {}",
        entries.describe()
    );
    match (call.ends.as_slice(), call.deliveries.as_slice()) {
        ([], []) | ([_], []) => Ok(false),
        ([end], [delivery])
            if write.oplog_index < end.oplog_index && end.oplog_index < delivery.oplog_index =>
        {
            Ok(true)
        }
        _ => anyhow::bail!("invalid trailer acknowledgement: {}", entries.describe()),
    }
}

/// A P3 HTTP send whose request the peer accepted without response headers while a monthly
/// quota stop arrives.
struct PendingHeaders {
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

/// The state when the peer holds the first request and the send Start is committed and open.
struct OpenSend {
    first: Request,
    start: OplogIndex,
    committed_prefix: Vec<OplogEntry>,
    raw: broadcast::Receiver<InterruptKind>,
    account: Arc<AtomicResourceEntry>,
}

async fn pending_headers(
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
    let mut scenario = PendingHeaders {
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
    let PendingHeaders {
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

impl PendingHeaders {
    async fn run(&mut self) -> anyhow::Result<()> {
        let open = self.reach_open_send().await?;
        let start = open.start;
        let committed_prefix = open.committed_prefix.clone();
        let first_key = self.stop_on_quota(open).await?;
        self.check_settled_accounting(start).await?;

        let durable = self.target.durable();
        if durable {
            self.recover(&first_key, start, &committed_prefix).await?;
            self.replay_completed_history(&first_key, start).await?;
        } else {
            self.probe_pool_slot(&first_key, start).await?;
        }
        // The accept loop remains active to reject extra network attempts after completion.
        tokio::time::sleep(QUIET_WINDOW).await;
        self.peer.assert_counts(if durable { 3 } else { 2 })?;
        Ok(())
    }

    /// Runs the guest until the peer accepted its request and the send Start is committed and
    /// open under the unfinished method.
    async fn reach_open_send(&mut self) -> anyhow::Result<OpenSend> {
        let first = self.peer.request().await?;
        ensure!(first.number == 1);
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let stored_key = &self.stored_key;
        let start = spin_until(
            OPEN_CALL_TIMEOUT,
            "committed open send with delivered request trailer write under unfinished method",
            move || async move {
                let entries = executor.committed_oplog(owned).await?;
                if !entries.starts_of(SEND).is_empty() {
                    assert_invocation(&entries, stored_key, 0)?;
                    ensure!(
                        count_agent_invocation_pair_since(&entries, OplogIndex::INITIAL) == (2, 1)
                    );
                    if !trailer_write_delivered(&entries)? {
                        return Ok(Err(entries.describe()));
                    }
                    return Ok(Ok(send_start(&entries, 0)?));
                }
                Ok(Err("no send Start yet".to_string()))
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
        self.peer.assert_counts(1)?;
        ensure!(self.target.worker.is_loaded().await);
        ensure!(!self.invocation.is_finished());
        info!(
            resource = ?self.quota.resource, mode = ?self.target.mode, key = %self.key,
            id = ?self.target.id, send_start = %start, http_key = %first.idempotency_key,
            requests = 1,
            "Peer accepted request; committed open P3 send; unfinished method; no response headers"
        );
        Ok(OpenSend {
            first,
            start,
            committed_prefix,
            raw,
            account,
        })
    }

    /// Exhausts the quota and checks that the stop closed the silent socket, unloaded the
    /// worker and left the send Start open. Returns the HTTP idempotency key of the first
    /// request.
    async fn stop_on_quota(&mut self, open: OpenSend) -> anyhow::Result<String> {
        let OpenSend {
            first,
            start,
            mut raw,
            account,
            ..
        } = open;
        let resource = self.quota.resource;
        let mode = self.target.mode;
        let durable = self.target.durable();
        let policy = self.quota.policy.clone();

        ensure!(!self.invocation.is_finished());
        self.peer.assert_counts(1)?;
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
        if resource == Resource::Storage {
            let other = if durable {
                AgentMode::Ephemeral
            } else {
                AgentMode::Durable
            };
            ensure!(!account.monthly_capacity_is_exhausted_for_test(other));
        }
        // Keep the response gate held until monthly stop closes the physical socket.
        self.peer.first_closed().await?;
        let Request {
            idempotency_key: first_key,
            respond,
            ..
        } = first;
        drop(respond);
        let worker = &self.target.worker;
        let invocation = &self.invocation;
        spin_until(
            GATE_TIMEOUT,
            "physical window closure",
            move || async move {
                Ok(if worker.is_loaded().await {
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

        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let stopped = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        assert_invocation(&stopped, &self.stored_key, 0)?;
        ensure!(
            send_start(&stopped, 0)? == start,
            "interruption must leave the original send Start open"
        );
        self.peer.assert_counts(1)?;
        let history = self.target.raw_history().await?;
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
    async fn check_settled_accounting(&self, start: OplogIndex) -> anyhow::Result<()> {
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
            ?resource, ?mode, send_start = %start, requests = 1,
            "Monthly stop closed silent HTTP socket and settled usage; send remains open"
        );
        Ok(())
    }

    /// Grants the quota and resumes the durable worker; the original send is reissued under
    /// the same Start and HTTP key and the method finishes once.
    async fn recover(
        &mut self,
        first_key: &str,
        start: OplogIndex,
        committed_prefix: &[OplogEntry],
    ) -> anyhow::Result<()> {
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
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        ensure!(send_start(&executor.committed_oplog(owned).await?, 0)? == start);
        second
            .respond
            .send(())
            .map_err(|_| anyhow::anyhow!("second HTTP response gate closed"))?;
        let resumed = within(
            HTTP_CALL_TIMEOUT,
            "retained HTTP invocation continuation and tail finalization",
            &mut self.invocation,
        )
        .await???;
        ensure!(resumed.into_typed::<Result<String, String>>()? == Ok("200 hi".to_string()));
        let recovered = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        let raw_recovered = executor.stored_oplog(&self.target.id).await;
        ensure!(raw_recovered.len() >= committed_prefix.len());
        ensure!(
            &raw_recovered[..committed_prefix.len()] == committed_prefix,
            "complete committed prefix must survive repair"
        );
        info!(
            ?recovered,
            "HTTP recovery oplog after body and request finalization"
        );
        ensure!(send_start(&recovered, 1)? == start);
        assert_settled_history(&recovered)?;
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
        ensure!(cached.into_typed::<Result<String, String>>()? == Ok("200 hi".to_string()));
        self.peer.assert_counts(2)?;
        info!(resource = ?self.quota.resource, key = %self.key, send_start = %start, requests = 2,
            "Original HTTP send repaired under same Start and HTTP key; one method Finished; second external request observed");
        Ok(())
    }

    /// Idle eviction forces completed history through a new Store before fresh work; the
    /// completed history makes no external request.
    async fn replay_completed_history(
        &mut self,
        first_key: &str,
        start: OplogIndex,
    ) -> anyhow::Result<()> {
        let worker = &self.target.worker;
        stop_when_idle(worker, "idle eviction before completed HTTP history").await?;
        wait_unloaded(worker, "unload before completed HTTP history").await?;
        settle_stops(worker).await?;
        let executor = &self.quota.executor;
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
            ensure!(
                third.idempotency_key != first_key,
                "completed HTTP history must not reissue a request"
            );
            third
                .respond
                .send(())
                .map_err(|_| anyhow::anyhow!("fresh HTTP response gate closed"))?;
            Ok::<_, anyhow::Error>(())
        };
        let (fresh, ()) = within(HTTP_CALL_TIMEOUT, "fresh HTTP invocation", async {
            tokio::try_join!(fresh, response)
        })
        .await??;
        ensure!(fresh.into_typed::<Result<String, String>>()? == Ok("200 hi".to_string()));
        self.peer.assert_counts(3)?;
        let history = executor
            .get_oplog(&self.target.owned, OplogIndex::INITIAL)
            .await?;
        ensure!(count_agent_invocation_pair_since(&history, OplogIndex::INITIAL) == (3, 3));
        let starts: Vec<_> = history
            .starts_of(SEND)
            .into_iter()
            .map(|entry| entry.oplog_index)
            .collect();
        ensure!(starts.len() == 2 && starts[0] == start);
        for send in starts {
            ensure!(history.call(send).terminal_count() == 1);
        }
        assert_settled_history(&history)?;
        assert_invocation(&history, &self.stored_key, 1)?;
        assert_invocation(&history, &stored_fresh_key, 1)?;
        info!(resource = ?self.quota.resource, key = %self.key, send_start = %start, requests = 3, "Completed HTTP history made no external request; fresh invocation completed");
        Ok(())
    }

    /// A different durable Worker must be able to acquire the single HTTP pool slot. The
    /// failed ephemeral invocation is never resumed or re-executed.
    async fn probe_pool_slot(&mut self, first_key: &str, start: OplogIndex) -> anyhow::Result<()> {
        let mut grant = self.quota.policy.clone();
        grant.available_durable_storage_byte_seconds = u64::MAX;
        grant.available_ephemeral_storage_byte_seconds = u64::MAX;
        self.quota.set_policy(grant).await?.await?;
        let executor = &self.quota.executor;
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
            second
                .respond
                .send(())
                .map_err(|_| anyhow::anyhow!("pool probe response gate closed"))?;
            Ok::<_, anyhow::Error>(())
        };
        let (probe, ()) = within(HTTP_CALL_TIMEOUT, "pool probe invocation", async {
            tokio::try_join!(probe, response)
        })
        .await??;
        ensure!(probe.into_typed::<Result<String, String>>()? == Ok("200 hi".to_string()));
        let failed = executor
            .get_oplog(&self.target.owned, OplogIndex::INITIAL)
            .await?;
        ensure!(send_start(&failed, 0)? == start);
        assert_invocation(&failed, &self.stored_key, 0)?;
        ensure!(count_agent_invocation_pair_since(&failed, OplogIndex::INITIAL) == (2, 1));
        ensure!(!self.target.worker.is_loaded().await);
        self.peer.assert_counts(2)?;
        info!(resource = ?self.quota.resource, key = %self.key, send_start = %start, requests = 2, "Ephemeral HTTP failure stayed terminal; independent durable Worker reused single pool slot");
        Ok(())
    }
}
