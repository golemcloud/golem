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

use super::*;
use crate::span_test_support::{Tracing, get_tracing_dependency as test_r_get_dep_tracing};

use futures::StreamExt;
use golem_common::model::quota::{ResourceLimit, ResourceRateLimit, TimePeriod};
use golem_common::model::{Pod, RoutingTable, ShardEpoch, ShardId};
use golem_service_base::clients::shard_manager::{
    ShardLease, ShardLeaseError, ShardManagerError, ShardRegistration,
};
use pretty_assertions::assert_eq;
use pretty_assertions::assert_matches;
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Mutex as StdMutex;
use test_r::test;
use uuid::Uuid;

test_r::enable!();

fn test_env_id() -> EnvironmentId {
    EnvironmentId::new()
}

fn test_resource_name() -> ResourceName {
    ResourceName("test-resource".to_string())
}

fn test_pod() -> Pod {
    Pod {
        ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        port: 9093,
    }
}

fn test_resource_definition_id() -> ResourceDefinitionId {
    ResourceDefinitionId::new()
}

fn bounded_lease(
    resource_definition_id: ResourceDefinitionId,
    epoch: u64,
    amount: u64,
) -> QuotaLease {
    bounded_lease_with_total(resource_definition_id, epoch, amount, amount)
}

fn bounded_lease_with_total(
    resource_definition_id: ResourceDefinitionId,
    epoch: u64,
    amount: u64,
    total_available_amount: u64,
) -> QuotaLease {
    QuotaLease::Bounded {
        resource_definition_id,
        pod: test_pod(),
        epoch: LeaseEpoch(epoch),
        allocation: amount,
        // A fresh grant is due with the common 200 ms renewal threshold.
        expires_at: (Instant::now() + Duration::from_millis(150)).into_std(),
        resource_limit: ResourceLimit::Rate(ResourceRateLimit {
            value: 1000,
            period: TimePeriod::Second,
            max: 1000,
        }),
        enforcement_action: EnforcementAction::Throttle,
        total_available_amount,
    }
}

/// Bounded lease expiring far beyond the test renewal threshold, so it is
/// only renewed when the renewal explicitly carries demand.
fn bounded_lease_with_distant_expiry(
    resource_definition_id: ResourceDefinitionId,
    epoch: u64,
    amount: u64,
    total_available_amount: u64,
) -> QuotaLease {
    QuotaLease::Bounded {
        resource_definition_id,
        pod: test_pod(),
        epoch: LeaseEpoch(epoch),
        allocation: amount,
        expires_at: (Instant::now() + Duration::from_secs(60)).into_std(),
        resource_limit: ResourceLimit::Rate(ResourceRateLimit {
            value: 1000,
            period: TimePeriod::Second,
            max: 1000,
        }),
        enforcement_action: EnforcementAction::Throttle,
        total_available_amount,
    }
}

fn ten_per_second_lease(
    rid: ResourceDefinitionId,
    epoch: u64,
    amount: u64,
    max: u64,
) -> QuotaLease {
    let mut lease = bounded_lease_with_distant_expiry(rid, epoch, amount, amount);
    if let QuotaLease::Bounded { resource_limit, .. } = &mut lease {
        *resource_limit = ResourceLimit::Rate(ResourceRateLimit {
            value: 10,
            period: TimePeriod::Second,
            max,
        });
    }
    lease
}

/// Lease with a very slow refill rate (1 token/hour).
/// Any deficit ≥ 1 → estimated_wait ≥ 3600s, well above a 60s threshold.
fn slow_rate_lease_with_total(
    resource_definition_id: ResourceDefinitionId,
    epoch: u64,
    amount: u64,
    total_available_amount: u64,
) -> QuotaLease {
    QuotaLease::Bounded {
        resource_definition_id,
        pod: test_pod(),
        epoch: LeaseEpoch(epoch),
        allocation: amount,
        expires_at: (Instant::now() + Duration::from_secs(60)).into_std(),
        resource_limit: ResourceLimit::Rate(ResourceRateLimit {
            value: 1,
            period: TimePeriod::Hour,
            max: 100,
        }),
        enforcement_action: EnforcementAction::Throttle,
        total_available_amount,
    }
}

/// Capacity lease (no refill — deficit can only be resolved by release).
fn capacity_lease_with_total(
    resource_definition_id: ResourceDefinitionId,
    epoch: u64,
    amount: u64,
    total_available_amount: u64,
) -> QuotaLease {
    use golem_common::model::quota::ResourceCapacityLimit;
    QuotaLease::Bounded {
        resource_definition_id,
        pod: test_pod(),
        epoch: LeaseEpoch(epoch),
        allocation: amount,
        expires_at: (Instant::now() + Duration::from_secs(60)).into_std(),
        resource_limit: ResourceLimit::Capacity(ResourceCapacityLimit { value: 100 }),
        enforcement_action: EnforcementAction::Throttle,
        total_available_amount,
    }
}

fn unlimited_lease() -> QuotaLease {
    QuotaLease::Unlimited {
        pod: test_pod(),
        expires_at: (Instant::now() + Duration::from_secs(300)).into_std(),
    }
}

type RenewFn =
    Box<dyn Fn(ResourceDefinitionId, u64, u64) -> Result<QuotaLease, QuotaError> + Send + Sync>;

#[derive(Debug, Clone)]
struct RenewCall {
    resource_definition_id: ResourceDefinitionId,
    epoch: u64,
    unused: u64,
    pending_reservations: Vec<PendingReservation>,
}

struct MockShardManager {
    acquire_response: StdMutex<Option<Result<QuotaLease, QuotaError>>>,
    acquire_calls: std::sync::atomic::AtomicUsize,
    acquire_gate: Option<Arc<tokio::sync::Semaphore>>,
    renew_gate: StdMutex<Option<Arc<tokio::sync::Semaphore>>>,
    batch_error: StdMutex<Option<ShardManagerError>>,
    renew_fn: StdMutex<Option<RenewFn>>,
    renewed: StdMutex<Vec<RenewCall>>,
    released: StdMutex<Vec<(ResourceDefinitionId, u64, u64)>>,
    /// The RPC and the endpoint of every quota call, in call order.
    endpoints: StdMutex<Vec<(&'static str, ExecutorEndpoint)>>,
}

impl MockShardManager {
    fn new() -> Self {
        Self {
            acquire_response: StdMutex::new(None),
            acquire_calls: std::sync::atomic::AtomicUsize::new(0),
            acquire_gate: None,
            renew_gate: StdMutex::new(None),
            batch_error: StdMutex::new(None),
            renew_fn: StdMutex::new(None),
            renewed: StdMutex::new(Vec::new()),
            released: StdMutex::new(Vec::new()),
            endpoints: StdMutex::new(Vec::new()),
        }
    }

    fn with_acquire(self, response: Result<QuotaLease, QuotaError>) -> Self {
        *self.acquire_response.lock().unwrap() = Some(response);
        self
    }

    fn with_renew_fn(
        self,
        f: impl Fn(ResourceDefinitionId, u64, u64) -> Result<QuotaLease, QuotaError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        *self.renew_fn.lock().unwrap() = Some(Box::new(f));
        self
    }

    fn releases(&self) -> Vec<(ResourceDefinitionId, u64, u64)> {
        self.released.lock().unwrap().clone()
    }

    fn renewed(&self) -> Vec<RenewCall> {
        self.renewed.lock().unwrap().clone()
    }

    fn endpoints(&self) -> Vec<(&'static str, ExecutorEndpoint)> {
        self.endpoints.lock().unwrap().clone()
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl ShardManager for MockShardManager {
    async fn get_live_shard_epoch(
        &self,
        _: golem_common::model::ShardId,
    ) -> Result<Option<golem_common::model::ShardEpoch>, ShardManagerError> {
        unimplemented!()
    }

    async fn get_routing_table(&self) -> Result<RoutingTable, ShardManagerError> {
        unimplemented!()
    }

    async fn register(
        &self,
        _endpoint: ExecutorEndpoint,
        _pod_name: Option<String>,
        _executor_id: Uuid,
    ) -> Result<ShardRegistration, ShardManagerError> {
        unimplemented!()
    }

    async fn renew_shard_lease(
        &self,
        _executor_id: Uuid,
        _shard_epochs: BTreeMap<ShardId, ShardEpoch>,
    ) -> Result<ShardLease, ShardLeaseError> {
        unimplemented!()
    }

    async fn deregister(
        &self,
        _executor_id: Uuid,
        _shard_epochs: BTreeMap<ShardId, ShardEpoch>,
    ) -> Result<(), ShardLeaseError> {
        unimplemented!()
    }

    async fn acquire_quota_lease(
        &self,
        _environment_id: EnvironmentId,
        _resource_name: ResourceName,
        endpoint: ExecutorEndpoint,
    ) -> Result<QuotaLease, QuotaError> {
        self.endpoints.lock().unwrap().push(("acquire", endpoint));
        self.acquire_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(gate) = &self.acquire_gate {
            gate.acquire().await.unwrap().forget();
        }
        self.acquire_response
            .lock()
            .unwrap()
            .clone()
            .expect("acquire_response not configured")
    }

    async fn renew_quota_lease(
        &self,
        resource_definition_id: ResourceDefinitionId,
        endpoint: ExecutorEndpoint,
        epoch: u64,
        unused: u64,
        pending_reservations: Vec<PendingReservation>,
    ) -> Result<QuotaLease, QuotaError> {
        self.endpoints.lock().unwrap().push(("renew", endpoint));
        self.renewed.lock().unwrap().push(RenewCall {
            resource_definition_id,
            epoch,
            unused,
            pending_reservations,
        });
        let result = {
            let guard = self.renew_fn.lock().unwrap();
            let f = guard.as_ref().expect("renew_fn not configured");
            f(resource_definition_id, epoch, unused)
        };
        let gate = self.renew_gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            gate.acquire().await.unwrap().forget();
        }
        result
    }

    async fn batch_renew_quota_leases(
        &self,
        endpoint: ExecutorEndpoint,
        renewals: Vec<BatchRenewalEntry>,
    ) -> Result<Vec<Result<QuotaLease, QuotaError>>, ShardManagerError> {
        if let Some(error) = self.batch_error.lock().unwrap().clone() {
            return Err(error);
        }
        let mut results = Vec::with_capacity(renewals.len());
        for entry in renewals {
            results.push(
                self.renew_quota_lease(
                    entry.resource_definition_id,
                    endpoint,
                    entry.epoch,
                    entry.unused,
                    entry.pending_reservations,
                )
                .await,
            );
        }
        Ok(results)
    }

    async fn release_quota_lease(
        &self,
        resource_definition_id: ResourceDefinitionId,
        endpoint: ExecutorEndpoint,
        epoch: u64,
        unused: u64,
    ) -> Result<(), QuotaError> {
        self.endpoints.lock().unwrap().push(("release", endpoint));
        self.released
            .lock()
            .unwrap()
            .push((resource_definition_id, epoch, unused));
        Ok(())
    }
}

/// Service without a running renewal loop. Tests drive `renew_all()` manually.
fn make_service(mock: MockShardManager) -> Arc<GrpcQuotaService> {
    GrpcQuotaService::new_inner(
        Arc::new(mock),
        ExecutorEndpoint::without_advertised_ip(9093),
        Duration::from_millis(200),
        Duration::from_secs(60),
    )
}

/// One span per renewal pass, not one for the lifetime of the renewal loop.
#[test]
async fn renew_all_records_one_closed_span_per_pass(tracing: &Tracing) {
    let svc = make_service(MockShardManager::new());

    let recorder = crate::span_test_support::record_spans(tracing);
    svc.renew_all().await;

    recorder.assert_closed_span("quota_renewal");
    recorder.assert_all_closed();
}

#[test]
fn expired_bounded_grant_cannot_serve_new_or_queued_reservations() {
    runtime_with_paused_time().block_on(async {
        let rid = test_resource_definition_id();
        let mock = MockShardManager::new().with_acquire(Ok(bounded_lease(rid, 1, 10)));
        *mock.batch_error.lock().unwrap() =
            Some(ShardManagerError::ConversionError("batch failed".into()));
        let svc = make_service(mock);
        let env = test_env_id();
        let name = test_resource_name();
        let mut holder = svc.acquire(env, name.clone(), 10, 0, None).await;
        let mut waiter = svc.acquire(env, name.clone(), 10, 0, None).await;
        let mut next = svc.acquire(env, name, 10, 0, None).await;

        tokio::time::advance(Duration::from_millis(149)).await;
        let ReserveResult::Ok(held) = svc.try_reserve(&mut holder, 8).await else {
            panic!("grant should still be valid before its deadline");
        };
        let mut queued = Box::pin(svc.try_reserve(&mut waiter, 3));
        assert!(futures::poll!(&mut queued).is_pending());

        tokio::time::advance(Duration::from_millis(1)).await;
        svc.renew_all().await;
        svc.commit(&mut holder, held, 0).await;
        assert!(futures::poll!(&mut queued).is_pending());
        let mut fresh = Box::pin(svc.try_reserve(&mut next, 3));
        assert!(futures::poll!(&mut fresh).is_pending());
    });
}

#[test]
fn expired_bounded_grant_retries_periodic_renewal_at_zero_threshold() {
    runtime_with_paused_time().block_on(async {
        let rid = test_resource_definition_id();
        let initial = bounded_lease(rid, 1, 10);
        let expired_reply = bounded_lease(rid, 2, 5);
        let mock = Arc::new(
            MockShardManager::new()
                .with_acquire(Ok(initial))
                .with_renew_fn(move |_, _, _| Ok(expired_reply.clone())),
        );
        let svc = GrpcQuotaService::new_inner(
            mock.clone(),
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::ZERO,
            Duration::from_secs(60),
        );
        let mut interest = svc
            .acquire(test_env_id(), test_resource_name(), 10, 0, None)
            .await;
        svc.renew_all().await;

        tokio::time::advance(Duration::from_millis(149)).await;
        svc.renew_all().await;
        assert!(
            mock.renewed().is_empty(),
            "do not renew a live grant at zero threshold"
        );

        tokio::time::advance(Duration::from_millis(1)).await;
        let mut reservation = Box::pin(svc.try_reserve(&mut interest, 3));
        assert!(
            futures::poll!(&mut reservation).is_pending(),
            "the demand reply has expired"
        );
        assert_eq!(mock.renewed().len(), 1);

        *mock.batch_error.lock().unwrap() =
            Some(ShardManagerError::ConversionError("batch failed".into()));
        svc.renew_all().await;
        assert!(futures::poll!(&mut reservation).is_pending());
        assert_eq!(
            mock.acquire_calls.load(std::sync::atomic::Ordering::SeqCst),
            1
        );

        *mock.batch_error.lock().unwrap() = None;
        *mock.renew_fn.lock().unwrap() =
            Some(Box::new(move |_, _, _| Ok(bounded_lease(rid, 3, 5))));
        svc.renew_all().await;
        assert_eq!(
            mock.acquire_calls.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        let calls = mock.renewed();
        assert_eq!(calls.len(), 2);
        assert_eq!((calls[1].resource_definition_id, calls[1].epoch), (rid, 2));
        assert_matches!(
            futures::poll!(&mut reservation),
            std::task::Poll::Ready(ReserveResult::Ok(Reservation::Bounded {
                epoch: LeaseEpoch(3),
                reserved: 3,
                ..
            }))
        );
    });
}

#[test]
fn periodic_renewal_waits_until_remaining_ttl_is_below_threshold() {
    runtime_with_paused_time().block_on(async {
        let rid = test_resource_definition_id();
        let mock = Arc::new(
            MockShardManager::new()
                .with_acquire(Ok(bounded_lease(rid, 1, 10)))
                .with_renew_fn(move |_, _, _| Ok(bounded_lease(rid, 2, 10))),
        );
        let svc = GrpcQuotaService::new_inner(
            mock.clone(),
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::from_millis(100),
            Duration::from_secs(60),
        );
        let mut interest = svc
            .acquire(test_env_id(), test_resource_name(), 10, 0, None)
            .await;
        assert_matches!(
            svc.try_reserve(&mut interest, 1).await,
            ReserveResult::Ok(_)
        );

        tokio::time::advance(Duration::from_millis(50)).await;
        svc.renew_all().await;
        assert!(mock.renewed().is_empty(), "do not renew at the threshold");

        tokio::time::advance(Duration::from_millis(1)).await;
        let mut pass = std::pin::pin!(svc.renew_all());
        assert!(
            futures::poll!(&mut pass).is_ready(),
            "a nonempty batch with an immediate reply must not block the pass"
        );
        assert_eq!(mock.renewed().len(), 1, "renew below the threshold");
    });
}

#[test]
fn bounded_grant_becoming_due_during_selection_renews_on_next_pass() {
    runtime_with_paused_time().block_on(async {
        let rid = test_resource_definition_id();
        let other = test_resource_definition_id();
        let mock = Arc::new(
            MockShardManager::new()
                .with_acquire(Ok(bounded_lease(rid, 1, 10)))
                .with_renew_fn(move |id, _, _| Ok(bounded_lease(id, 2, 10))),
        );
        let svc = GrpcQuotaService::new_inner(
            mock.clone(),
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::from_millis(100),
            Duration::from_secs(60),
        );
        let env = test_env_id();
        let [a, b] = futures::future::join_all(
            ["alpha", "beta"].map(|name| svc.acquire(env, ResourceName(name.into()), 10, 0, None)),
        )
        .await
        .try_into()
        .ok()
        .unwrap();

        // Read the selection order without depending on the map's hash seed.
        let mut ordered = Vec::new();
        svc.state
            .retain_async(|key, entry| {
                ordered.push((key.1.clone(), entry.clone()));
                true
            })
            .await;
        let (mut first, mut last) = if a.resource_name == ordered[0].0 {
            (a, b)
        } else {
            (b, a)
        };
        assert_matches!(svc.try_reserve(&mut first, 1).await, ReserveResult::Ok(_));
        *mock.acquire_response.lock().unwrap() =
            Some(Ok(bounded_lease_with_distant_expiry(other, 1, 10, 10)));
        assert_matches!(svc.try_reserve(&mut last, 1).await, ReserveResult::Ok(_));

        tokio::time::advance(Duration::from_millis(50)).await;
        let gate = ordered[1].1.inner.lock().await;
        let mut pass = std::pin::pin!(svc.renew_all());
        assert!(futures::poll!(&mut pass).is_pending());
        tokio::time::advance(Duration::from_millis(1)).await;
        drop(gate);
        pass.await;
        assert!(
            mock.renewed().is_empty(),
            "do not add a grant that was not due when selected"
        );

        svc.renew_all().await;
        let calls = mock.renewed();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].resource_definition_id, rid);
    });
}

#[test]
fn periodic_batch_uses_current_grants_in_request_order() {
    runtime_with_paused_time().block_on(async {
        let lost = test_resource_definition_id();
        let refreshed = test_resource_definition_id();
        let first = test_resource_definition_id();
        let last = test_resource_definition_id();
        let mock = Arc::new(MockShardManager::new().with_renew_fn(move |id, epoch, _| {
            match (id, epoch) {
                (id, 1) if id == lost => Err(QuotaError::LeaseNotFound("gone".into())),
                (id, 1) if id == refreshed => Ok(bounded_lease(id, 2, 13)),
                (id, 2) if id == refreshed => Ok(bounded_lease(id, 3, 13)),
                (id, 1) if id == first => Ok(bounded_lease(id, 4, 17)),
                (id, 1) if id == last => Ok(bounded_lease(id, 5, 29)),
                _ => panic!("unexpected renewal of {id} at epoch {epoch}"),
            }
        }));
        let svc = GrpcQuotaService::new_inner(
            mock.clone(),
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::ZERO,
            Duration::from_secs(60),
        );
        let env = test_env_id();
        let mut interests = futures::future::join_all(
            ["alpha", "beta", "gamma", "delta"]
                .map(|name| svc.acquire(env, ResourceName(name.into()), 30, 0, None)),
        )
        .await;

        // Use the pass's traversal order without depending on the hash seed.
        // The map does not change between these traversals.
        let mut ordered = Vec::new();
        svc.state
            .retain_async(|key, entry| {
                ordered.push((key.1.clone(), entry.clone()));
                true
            })
            .await;
        interests.sort_by_key(|interest| {
            ordered
                .iter()
                .position(|(name, _)| name == &interest.resource_name)
                .unwrap()
        });
        let [
            mut loses_grant,
            mut gets_live_grant,
            mut waits,
            mut last_interest,
        ]: [_; 4] = interests.try_into().ok().unwrap();

        futures::stream::iter([
            (&mut loses_grant, lost),
            (&mut gets_live_grant, refreshed),
            (&mut waits, first),
        ])
        .for_each(|(interest, id)| {
            let (mock, svc) = (&mock, &svc);
            async move {
                *mock.acquire_response.lock().unwrap() = Some(Ok(bounded_lease(id, 1, 7)));
                assert_matches!(svc.try_reserve(interest, 1).await, ReserveResult::Ok(_));
            }
        })
        .await;
        *mock.acquire_response.lock().unwrap() = Some(Ok(bounded_lease(last, 1, 11)));
        svc.renew_all().await;
        tokio::time::advance(Duration::from_millis(150)).await;

        *mock.batch_error.lock().unwrap() =
            Some(ShardManagerError::ConversionError("batch failed".into()));
        let mut waiting = Box::pin(svc.try_reserve(&mut waits, 9));
        assert!(futures::poll!(&mut waiting).is_pending());
        *mock.batch_error.lock().unwrap() = None;

        // Stop the pass at its last selection lock. The earlier slots have
        // been selected, but no slot is locked for the batch yet.
        let gate = ordered[3].1.inner.lock().await;
        let mut pass = Box::pin(svc.renew_all());
        assert!(futures::poll!(&mut pass).is_pending());

        let mut losing = Box::pin(svc.try_reserve(&mut loses_grant, 2));
        assert!(futures::poll!(&mut losing).is_pending());
        let mut demand = Box::pin(svc.try_reserve(&mut gets_live_grant, 3));
        assert_matches!(
            futures::poll!(&mut demand),
            std::task::Poll::Ready(ReserveResult::Ok(Reservation::Bounded {
                epoch: LeaseEpoch(2),
                reserved: 3,
                ..
            }))
        );
        *mock.acquire_response.lock().unwrap() =
            Some(Err(QuotaError::LeaseNotFound("gone".into())));

        drop(gate);
        pass.await;

        let granted = futures::poll!(&mut waiting);
        let calls: Vec<_> = mock
            .renewed()
            .iter()
            .map(|call| (call.resource_definition_id, call.epoch, call.unused))
            .collect();
        let on_own_grant = matches!(
            granted,
            std::task::Poll::Ready(ReserveResult::Ok(Reservation::Bounded {
                resource_definition_id,
                epoch: LeaseEpoch(4),
                reserved: 9,
                ..
            })) if resource_definition_id == first
        );
        assert!(on_own_grant, "waiter received the wrong grant: {granted:?}");
        assert_eq!(
            calls,
            [
                (lost, 1, 6),
                (refreshed, 1, 6),
                (first, 1, 6),
                (last, 1, 11)
            ]
        );
        assert_matches!(
            svc.try_reserve(&mut last_interest, 19).await,
            ReserveResult::Ok(Reservation::Bounded {
                resource_definition_id,
                epoch: LeaseEpoch(5),
                reserved: 19,
                ..
            }) if resource_definition_id == last
        );
        assert_eq!(mock.renewed().len(), calls.len());
    });
}

#[test]
fn expired_unlimited_grant_waits_for_a_live_replacement() {
    runtime_with_paused_time().block_on(async {
        let mock = Arc::new(MockShardManager::new().with_acquire(Ok(unlimited_lease())));
        let svc = GrpcQuotaService::new_inner(
            mock.clone(),
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::ZERO,
            Duration::from_secs(60),
        );
        let mut interest = svc
            .acquire(
                test_env_id(),
                test_resource_name(),
                10,
                max_credit_for(10),
                None,
            )
            .await;
        let acquisitions = || mock.acquire_calls.load(std::sync::atomic::Ordering::SeqCst);
        tokio::time::advance(Duration::from_millis(299_999)).await;
        assert_matches!(
            svc.try_reserve(&mut interest, 3).await,
            ReserveResult::Ok(Reservation::Unlimited)
        );
        svc.renew_all().await;
        assert_eq!(
            acquisitions(),
            1,
            "do not renew a live grant at zero threshold"
        );

        tokio::time::advance(Duration::from_millis(1)).await;
        let mut reservation = Box::pin(svc.try_reserve(&mut interest, 3));
        assert!(futures::poll!(&mut reservation).is_pending());
        // The reply arrives after all of its TTL has elapsed.
        svc.renew_all().await;
        assert_eq!(acquisitions(), 2, "reacquire by name at expiry");
        assert!(futures::poll!(&mut reservation).is_pending());

        drop(reservation);
        let mut surviving_interest = svc
            .acquire(
                interest.environment_id,
                interest.resource_name.clone(),
                0,
                0,
                None,
            )
            .await;
        let mut reservation = Box::pin(svc.try_reserve(&mut surviving_interest, 4));
        assert!(futures::poll!(&mut reservation).is_pending());
        *mock.acquire_response.lock().unwrap() =
            Some(Ok(bounded_lease(test_resource_definition_id(), 1, 5)));
        svc.renew_all().await;
        assert_matches!(
            futures::poll!(&mut reservation),
            std::task::Poll::Ready(ReserveResult::Ok(Reservation::Bounded { reserved: 4, .. }))
        );
    });
}

#[test]
fn expired_unlimited_grant_sends_demand_after_bounded_replacement() {
    runtime_with_paused_time().block_on(async {
        let rid = test_resource_definition_id();
        let mock = Arc::new(
            MockShardManager::new()
                .with_acquire(Ok(unlimited_lease()))
                .with_renew_fn(move |_, _, _| Ok(capacity_lease_with_total(rid, 8, 60, 100))),
        );
        let svc = GrpcQuotaService::new_inner(
            mock.clone(),
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::ZERO,
            Duration::from_secs(60),
        );
        let mut interest = svc
            .acquire(test_env_id(), test_resource_name(), 100, 0, None)
            .await;
        svc.renew_all().await;
        tokio::time::advance(Duration::from_secs(300)).await;
        let mut reservation = Box::pin(svc.try_reserve(&mut interest, 60));
        assert!(futures::poll!(&mut reservation).is_pending());
        assert!(mock.renewed().is_empty());

        *mock.acquire_response.lock().unwrap() =
            Some(Ok(capacity_lease_with_total(rid, 7, 50, 100)));
        svc.renew_all().await;

        let calls = mock.renewed();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            (
                calls[0].resource_definition_id,
                calls[0].epoch,
                calls[0].unused
            ),
            (rid, 7, 50)
        );
        assert_matches!(
            calls[0].pending_reservations.as_slice(),
            [PendingReservation { amount: 60, .. }]
        );
        assert_matches!(
            futures::poll!(&mut reservation),
            std::task::Poll::Ready(ReserveResult::Ok(Reservation::Bounded {
                resource_definition_id, epoch: LeaseEpoch(8), reserved: 60, ..
            })) if resource_definition_id == rid
        );
    });
}

#[test]
fn failed_early_unlimited_renewal_keeps_live_grant() {
    runtime_with_paused_time().block_on(async {
        let mock = Arc::new(MockShardManager::new().with_acquire(Ok(unlimited_lease())));
        let svc = GrpcQuotaService::new_inner(
            mock.clone(),
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::from_secs(2),
            Duration::from_secs(60),
        );
        let mut interest = svc
            .acquire(test_env_id(), test_resource_name(), 10, 0, None)
            .await;
        assert_matches!(
            svc.try_reserve(&mut interest, 3).await,
            ReserveResult::Ok(Reservation::Unlimited)
        );
        let acquisitions = || mock.acquire_calls.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(acquisitions(), 1);

        tokio::time::advance(Duration::from_secs(299)).await;
        *mock.acquire_response.lock().unwrap() =
            Some(Err(QuotaError::ConversionError("temporary refusal".into())));
        svc.renew_all().await;
        assert_eq!(acquisitions(), 2, "renew once without reacquiring");
        assert_matches!(
            svc.try_reserve(&mut interest, 3).await,
            ReserveResult::Ok(Reservation::Unlimited)
        );
    });
}

fn runtime_with_paused_time() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap()
}

#[test]
#[test_r::timeout("10s")]
async fn reservation_joins_in_flight_background_acquire() {
    let rid = test_resource_definition_id();
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let mut mock =
        MockShardManager::new().with_acquire(Ok(bounded_lease_with_distant_expiry(rid, 1, 4, 4)));
    mock.acquire_gate = Some(gate.clone());
    let mock = Arc::new(mock);
    let svc = GrpcQuotaService::new_inner(
        mock.clone(),
        ExecutorEndpoint::without_advertised_ip(9093),
        Duration::from_millis(200),
        Duration::from_secs(60),
    );
    let mut interest = svc
        .acquire(test_env_id(), test_resource_name(), 4, 0, None)
        .await;

    let mut renewal = Box::pin(svc.renew_all());
    assert!(futures::poll!(&mut renewal).is_pending());
    let mut reservation = Box::pin(svc.try_reserve(&mut interest, 2));
    assert!(futures::poll!(&mut reservation).is_pending());
    assert_eq!(
        mock.acquire_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a reservation must not replace an in-flight quota lease"
    );

    gate.add_permits(1);
    let ((), first) = tokio::join!(renewal, reservation);
    assert_matches!(
        first,
        ReserveResult::Ok(Reservation::Bounded { reserved: 2, .. })
    );
    assert_matches!(
        svc.try_reserve(&mut interest, 2).await,
        ReserveResult::Ok(Reservation::Bounded { reserved: 2, .. })
    );
    assert_eq!(
        mock.acquire_calls.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

#[test]
#[test_r::timeout("10s")]
async fn first_reservation_exceeding_baseline_share_is_served_by_demand_renewal() {
    let rid = test_resource_definition_id();
    // The acquire grants only the baseline share of the pool (50 of 100);
    // the demand-carrying renewal re-grants 90, enough for the queued 60.
    let mock = Arc::new(
        MockShardManager::new()
            .with_acquire(Ok(bounded_lease_with_distant_expiry(rid, 1, 50, 100)))
            .with_renew_fn(move |_, _, _| Ok(bounded_lease_with_distant_expiry(rid, 2, 90, 100))),
    );
    let svc = GrpcQuotaService::new_inner(
        mock.clone(),
        ExecutorEndpoint::without_advertised_ip(9093),
        Duration::from_millis(200),
        Duration::from_secs(60),
    );

    let interest = svc
        .acquire(test_env_id(), test_resource_name(), 100, 0, None)
        .await;

    // 60 is globally satisfiable (total_available 100) but above the baseline
    // share, so the demand-blind acquire cannot serve it inline.
    let svc2 = svc.clone();
    let mut interest2 = interest.clone();
    let task = tokio::spawn(async move { svc2.try_reserve(&mut interest2, 60).await });

    let result = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect(
            "first reservation must be served by a demand-carrying renewal \
                 following the acquire, not parked until the near-expiry renewal",
        )
        .unwrap();
    assert_matches!(
        result,
        ReserveResult::Ok(Reservation::Bounded { reserved: 60, .. })
    );

    // The demand-carrying renewal renewed the just-acquired lease and
    // reported the queued reservation to the shard manager.
    let renewed = mock.renewed();
    assert_eq!(renewed.len(), 1);
    assert_eq!(renewed[0].resource_definition_id, rid);
    assert_eq!(renewed[0].epoch, 1);
    assert_eq!(renewed[0].unused, 50);
    assert_eq!(
        renewed[0]
            .pending_reservations
            .iter()
            .map(|p| p.amount)
            .collect::<Vec<_>>(),
        vec![60]
    );
}

#[test]
#[test_r::timeout("10s")]
async fn reacquired_lost_lease_is_followed_by_demand_renewal() {
    let rid = test_resource_definition_id();
    // The demand-blind re-acquire grants only the baseline share of the
    // pool (50 of 100); the demand-carrying follow-up renewal re-grants 90,
    // enough for the queued 60.
    let mock = Arc::new(
        MockShardManager::new()
            .with_acquire(Ok(bounded_lease_with_distant_expiry(rid, 1, 50, 100)))
            .with_renew_fn(move |_, _, _| Ok(bounded_lease_with_distant_expiry(rid, 2, 90, 100))),
    );
    let svc = GrpcQuotaService::new_inner(
        mock.clone(),
        ExecutorEndpoint::without_advertised_ip(9093),
        Duration::from_millis(200),
        Duration::from_secs(60),
    );

    let interest = svc
        .acquire(test_env_id(), test_resource_name(), 100, 0, None)
        .await;

    // A waiter queued on the lost lease: the next renewal pass re-acquires it.
    let (tx, mut rx) = watch::channel(WaiterState::default());
    {
        let key: ResourceKey = (interest.environment_id, interest.resource_name.clone());
        let slot_mutex = svc.get_slot(&key).await.unwrap();
        let mut slot = slot_mutex.inner.lock().await;
        slot.waiters.push(Waiter::with_credit(60, 0, tx));
    }

    // Phase 4 of the renewal pass re-acquires the lost lease. Without a
    // demand-carrying follow-up renewal the waiter would stay parked until
    // the lease is close to expiry, which is 60s - threshold away.
    svc.renew_all().await;

    tokio::time::timeout(Duration::from_secs(2), rx.changed())
        .await
        .expect(
            "a waiter queued on a reacquired lease must be served by a \
                 demand-carrying renewal following the re-acquire",
        )
        .unwrap();
    assert_matches!(rx.borrow().outcome, WaiterOutcome::Available);

    let renewed = mock.renewed();
    assert_eq!(renewed.len(), 1);
    assert_eq!(
        renewed[0]
            .pending_reservations
            .iter()
            .map(|p| p.amount)
            .collect::<Vec<_>>(),
        vec![60]
    );
}

#[test]
async fn acquire_bounded_lease() {
    let rid = test_resource_definition_id();
    let mock = MockShardManager::new().with_acquire(Ok(bounded_lease(rid, 1, 100)));
    let svc = make_service(mock);

    let interest = svc
        .acquire(test_env_id(), test_resource_name(), 100, 0, None)
        .await;
    assert_eq!(interest.resource_name, test_resource_name());
}

#[test]
async fn acquire_is_idempotent() {
    let rid = test_resource_definition_id();
    let mock = MockShardManager::new()
        .with_acquire(Ok(bounded_lease_with_distant_expiry(rid, 1, 100, 100)));
    let svc = make_service(mock);

    let env_id = test_env_id();
    let name = test_resource_name();

    let mut interest1 = svc.acquire(env_id, name.clone(), 100, 0, None).await;
    let mut interest2 = svc.acquire(env_id, name.clone(), 100, 0, None).await;

    let r1 = svc.try_reserve(&mut interest1, 50).await;
    assert_matches!(
        r1,
        ReserveResult::Ok(Reservation::Bounded { reserved: 50, .. })
    );

    let r2 = svc.try_reserve(&mut interest2, 50).await;
    assert_matches!(
        r2,
        ReserveResult::Ok(Reservation::Bounded { reserved: 50, .. })
    );
    // 100 units fully consumed — exhaustion behaviour is tested in reserve_drains_allocation.
}

#[test]
async fn reserve_bounded_success() {
    let rid = test_resource_definition_id();
    let mock = MockShardManager::new()
        .with_acquire(Ok(bounded_lease_with_distant_expiry(rid, 1, 100, 100)));
    let svc = make_service(mock);

    let mut interest = svc
        .acquire(test_env_id(), test_resource_name(), 100, 0, None)
        .await;
    let result = svc.try_reserve(&mut interest, 30).await;
    match result {
        ReserveResult::Ok(Reservation::Bounded {
            resource_definition_id,
            epoch,
            reserved,
            ..
        }) => {
            assert_eq!(resource_definition_id, rid);
            assert_eq!(epoch, LeaseEpoch(1));
            assert_eq!(reserved, 30);
        }
        other => panic!("Expected Bounded reservation, got {:?}", other),
    }
}

#[test]
fn zero_inline_wait_allows_cold_and_warm_grants() {
    runtime_with_paused_time().block_on(async {
        for warm in [true, false] {
            for amount in [31, 30] {
                let rid = test_resource_definition_id();
                let mock = Arc::new(
                    MockShardManager::new()
                        .with_acquire(Ok(bounded_lease_with_distant_expiry(rid, 1, 30, 30))),
                );
                let svc = GrpcQuotaService::new_inner(
                    mock.clone(),
                    ExecutorEndpoint::without_advertised_ip(9093),
                    Duration::from_secs(20),
                    Duration::ZERO,
                );
                let mut interest = svc
                    .acquire(test_env_id(), test_resource_name(), 30, 0, None)
                    .await;
                if warm {
                    svc.renew_all().await;
                }
                let before = Instant::now();
                let result = svc.try_reserve(&mut interest, amount).await;
                if amount == 30 {
                    assert_matches!(result, ReserveResult::Ok(Reservation::Bounded {
                        resource_definition_id, reserved: 30, ..
                    }) if resource_definition_id == rid);
                } else {
                    assert_matches!(
                        result,
                        ReserveResult::InsufficientAllocation {
                            enforcement_action: EnforcementAction::Throttle,
                            estimated_wait_nanos: Some(1_000_000_000),
                        }
                    );
                }
                assert_eq!(Instant::now(), before);
                assert!(mock.renewed().is_empty());
            }
        }
    });
}

#[test]
fn waiter_timeout_uses_latest_enforcement_action() {
    runtime_with_paused_time().block_on(async {
        for poll_after_policy_change in [false, true] {
            let rid = test_resource_definition_id();
            let started = Instant::now();
            let mut initial = ten_per_second_lease(rid, 1, 0, 10);
            if let QuotaLease::Bounded {
                enforcement_action, ..
            } = &mut initial
            {
                *enforcement_action = EnforcementAction::Terminate;
            }
            let mock = Arc::new(
                MockShardManager::new()
                    .with_acquire(Ok(initial))
                    .with_renew_fn(move |_, epoch, _| {
                        let mut lease = ten_per_second_lease(rid, epoch + 1, 0, 10);
                        if let QuotaLease::Bounded {
                            enforcement_action, ..
                        } = &mut lease
                        {
                            *enforcement_action =
                                if Instant::now() - started < Duration::from_secs(1) {
                                    EnforcementAction::Terminate
                                } else {
                                    EnforcementAction::Reject
                                };
                        }
                        Ok(lease)
                    }),
            );
            let svc = GrpcQuotaService::new_inner(
                mock,
                ExecutorEndpoint::without_advertised_ip(9093),
                Duration::from_secs(20),
                Duration::from_secs(3),
            );
            let mut interest = svc
                .acquire(test_env_id(), test_resource_name(), 10, 0, None)
                .await;
            let mut reservation = Box::pin(svc.try_reserve(&mut interest, 10));
            assert!(futures::poll!(&mut reservation).is_pending());
            tokio::time::advance(Duration::from_secs(1)).await;
            tokio::task::yield_now().await;
            if poll_after_policy_change {
                assert!(futures::poll!(&mut reservation).is_pending());
            }
            tokio::time::advance(Duration::from_secs(2)).await;
            assert_matches!(
                futures::poll!(&mut reservation),
                std::task::Poll::Ready(ReserveResult::InsufficientAllocation {
                    enforcement_action: EnforcementAction::Reject,
                    ..
                })
            );
            assert_eq!(Instant::now() - started, Duration::from_secs(3));
        }
    });
}

#[test]
fn published_rejection_survives_late_poll() {
    runtime_with_paused_time().block_on(async {
        for late_poll in [false, true] {
            let rid = test_resource_definition_id();
            let started = Instant::now();
            let mut initial = ten_per_second_lease(rid, 1, 0, 10);
            if let QuotaLease::Bounded {
                enforcement_action, ..
            } = &mut initial
            {
                *enforcement_action = EnforcementAction::Terminate;
            }
            let mock = Arc::new(
                MockShardManager::new()
                    .with_acquire(Ok(initial))
                    .with_renew_fn(move |_, epoch, _| {
                        let changed = Instant::now() - started >= Duration::from_secs(1);
                        let mut lease =
                            ten_per_second_lease(rid, epoch + 1, 0, if changed { 5 } else { 10 });
                        if let QuotaLease::Bounded {
                            enforcement_action, ..
                        } = &mut lease
                        {
                            *enforcement_action = if changed {
                                EnforcementAction::Reject
                            } else {
                                EnforcementAction::Terminate
                            };
                        }
                        Ok(lease)
                    }),
            );
            let svc = GrpcQuotaService::new_inner(
                mock,
                ExecutorEndpoint::without_advertised_ip(9093),
                Duration::from_secs(20),
                Duration::from_secs(3),
            );
            let mut interest = svc
                .acquire(test_env_id(), test_resource_name(), 10, 0, None)
                .await;
            let mut reservation = Box::pin(svc.try_reserve(&mut interest, 10));
            assert!(futures::poll!(&mut reservation).is_pending());
            tokio::time::advance(Duration::from_secs(1)).await;
            tokio::task::yield_now().await;
            if late_poll {
                tokio::time::advance(Duration::from_secs(2)).await;
            }
            assert_matches!(
                futures::poll!(&mut reservation),
                std::task::Poll::Ready(ReserveResult::InsufficientAllocation {
                    enforcement_action: EnforcementAction::Reject,
                    ..
                })
            );
        }
    });
}

#[test]
fn zero_inline_wait_refreshes_an_expired_bounded_lease() {
    runtime_with_paused_time().block_on(async {
        for replacement_amount in [10, 0] {
            let rid = test_resource_definition_id();
            let mock = Arc::new(
                MockShardManager::new()
                    .with_acquire(Ok(ten_per_second_lease(rid, 1, 10, 10)))
                    .with_renew_fn(move |_, epoch, _| {
                        let mut lease =
                            ten_per_second_lease(rid, epoch + 1, replacement_amount, 10);
                        if let QuotaLease::Bounded {
                            enforcement_action, ..
                        } = &mut lease
                        {
                            *enforcement_action = EnforcementAction::Reject;
                        }
                        Ok(lease)
                    }),
            );
            let svc = GrpcQuotaService::new_inner(
                mock.clone(),
                ExecutorEndpoint::without_advertised_ip(9093),
                Duration::from_secs(20),
                Duration::ZERO,
            );
            let mut interest = svc
                .acquire(test_env_id(), test_resource_name(), 10, 0, None)
                .await;
            assert_matches!(
                svc.try_reserve(&mut interest, 1).await,
                ReserveResult::Ok(_)
            );
            let entry = svc
                .get_slot(&(interest.environment_id, interest.resource_name.clone()))
                .await
                .unwrap();
            if let TrackedLease::Bounded(lease) = &mut entry.inner.lock().await.lease {
                lease.expires_at = Instant::now() - Duration::from_millis(1);
            }
            let started = Instant::now();
            let result = svc.try_reserve(&mut interest, 2).await;
            if replacement_amount == 10 {
                assert_matches!(
                    result,
                    ReserveResult::Ok(Reservation::Bounded {
                        epoch: LeaseEpoch(2),
                        reserved: 2,
                        ..
                    })
                );
            } else {
                assert_matches!(
                    result,
                    ReserveResult::InsufficientAllocation {
                        enforcement_action: EnforcementAction::Reject,
                        ..
                    }
                );
            }
            assert_eq!(mock.renewed().len(), 1);
            assert_eq!(Instant::now(), started);
        }
    });
}

#[test]
async fn reserve_unlimited() {
    let mock = MockShardManager::new().with_acquire(Ok(unlimited_lease()));
    let svc = make_service(mock);
    let mut interest = svc
        .acquire(test_env_id(), test_resource_name(), 100, 0, None)
        .await;
    assert_matches!(
        svc.try_reserve(&mut interest, 999).await,
        ReserveResult::Ok(Reservation::Unlimited)
    );
}

#[test]
fn reserve_drains_allocation() {
    runtime_with_paused_time().block_on(async {
        let rid = test_resource_definition_id();
        // Capacity resource. Renewal returns total_available=0 so the
        // waiter is rejected (no refill, estimated_wait=None → always reject).
        let mock = Arc::new(
            MockShardManager::new()
                .with_acquire(Ok(capacity_lease_with_total(rid, 1, 100, 100)))
                .with_renew_fn(move |_, _, _| Ok(capacity_lease_with_total(rid, 2, 0, 0))),
        );
        let svc = GrpcQuotaService::new_inner(
            mock.clone(),
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::from_millis(200),
            Duration::from_millis(60),
        );
        let mut interest = svc
            .acquire(test_env_id(), test_resource_name(), 100, 0, None)
            .await;

        assert_matches!(
            svc.try_reserve(&mut interest, 40).await,
            ReserveResult::Ok(_)
        );
        assert_matches!(
            svc.try_reserve(&mut interest, 40).await,
            ReserveResult::Ok(_)
        );
        assert_matches!(
            svc.try_reserve(&mut interest, 20).await,
            ReserveResult::Ok(_)
        );

        // Allocation exhausted. Spawn a waiter for 1 unit — it enters the queue.
        let svc2 = svc.clone();
        let mut interest2 = interest.clone();
        let task = tokio::spawn(async move { svc2.try_reserve(&mut interest2, 1).await });

        // notify_demand may resolve the waiter inline; only call renew_all if
        // the task is still waiting after notify_demand completes.
        let key: ResourceKey = (interest.environment_id, interest.resource_name.clone());
        let needs_renew = loop {
            tokio::task::yield_now().await;
            if task.is_finished() {
                break false;
            }
            if let Some(slot_mutex) = svc.get_slot(&key).await
                && !slot_mutex.inner.lock().await.waiters.is_empty()
            {
                break true;
            }
        };

        if needs_renew {
            svc.renew_all().await;
        }

        let result = task.await.unwrap();
        assert!(
            matches!(result, ReserveResult::InsufficientAllocation { .. }),
            "got {:?}",
            result
        );
    });
}

#[test]
async fn reserve_globally_impossible_rejected_after_renewal() {
    let rid = test_resource_definition_id();
    // Slow rate (1/hour), total_available=10 < amount=11.
    // deficit=1 → estimated_wait=3600s >> 60s threshold → rejected by process_waiters.
    let svc = GrpcQuotaService::new_inner(
        Arc::new(
            MockShardManager::new()
                .with_acquire(Ok(slow_rate_lease_with_total(rid, 1, 0, 10)))
                .with_renew_fn(move |_, _, _| Ok(slow_rate_lease_with_total(rid, 2, 0, 10))),
        ),
        ExecutorEndpoint::without_advertised_ip(9093),
        Duration::from_millis(200),
        Duration::from_secs(60),
    );
    let interest = svc
        .acquire(test_env_id(), test_resource_name(), 100, 0, None)
        .await;

    let svc2 = svc.clone();
    let mut interest2 = interest.clone();
    let task = tokio::spawn(async move { svc2.try_reserve(&mut interest2, 11).await });

    // notify_demand (called inside try_reserve) may resolve the waiter
    // immediately via the inline renewal. if it does, the task completes
    // without ever needing renew_all.
    let key: ResourceKey = (interest.environment_id, interest.resource_name.clone());
    let needs_renew = loop {
        tokio::task::yield_now().await;
        if task.is_finished() {
            break false;
        }
        if let Some(slot) = svc.get_slot(&key).await
            && !slot.inner.lock().await.waiters.is_empty()
        {
            break true;
        }
    };

    if needs_renew {
        svc.renew_all().await;
    }

    let result = task.await.unwrap();
    assert_matches!(
        result,
        ReserveResult::InsufficientAllocation {
            estimated_wait_nanos: Some(_),
            ..
        }
    );
}

#[test]
async fn waiter_rejected_when_globally_impossible_after_renewal() {
    let rid = test_resource_definition_id();
    // Acquire: total_available = 100 → waiter can enter queue.
    // Renewal: total_available drops to 5, slow rate (1/hour) →
    //          estimated wait = 5 × 3600s = 18000s >> 60s threshold → reject.
    let mock = Arc::new(
        MockShardManager::new()
            .with_acquire(Ok(bounded_lease_with_total(rid, 1, 0, 100)))
            .with_renew_fn(move |_, _, _| Ok(slow_rate_lease_with_total(rid, 2, 0, 5))),
    );

    let svc = GrpcQuotaService::new_inner(
        mock.clone(),
        ExecutorEndpoint::without_advertised_ip(9093),
        Duration::from_millis(200),
        Duration::from_secs(60),
    );

    let interest = svc
        .acquire(test_env_id(), test_resource_name(), 100, 0, None)
        .await;

    // Prime the slot: the new acquire design inserts a Lost placeholder;
    // phase 4 of the first renew_all does the initial acquire_quota_lease.
    svc.renew_all().await;

    // Add a waiter for 10 units — possible at acquire time, rejected after renewal.
    let (tx, rx) = watch::channel(WaiterState::default());
    {
        let key: ResourceKey = (interest.environment_id, interest.resource_name.clone());
        let slot_mutex = svc.get_slot(&key).await.unwrap();
        let mut slot = slot_mutex.inner.lock().await;
        slot.waiters.push(Waiter::with_credit(10, 0, tx));
    }

    svc.renew_all().await;

    let result = rx.borrow().outcome;
    assert_matches!(
        result,
        WaiterOutcome::Insufficient {
            estimated_wait_time: Some(_),
            ..
        }
    );
}

#[test]
async fn waiters_served_in_priority_order() {
    let rid = test_resource_definition_id();
    // Initial: 0 allocation, total = 100.
    // Renewal gives 30 — enough for one 20-unit waiter.
    let mock = Arc::new(
        MockShardManager::new()
            .with_acquire(Ok(bounded_lease_with_total(rid, 1, 0, 100)))
            .with_renew_fn(move |_, _, _| Ok(bounded_lease_with_distant_expiry(rid, 2, 30, 30))),
    );

    let svc = GrpcQuotaService::new_inner(
        mock.clone(),
        ExecutorEndpoint::without_advertised_ip(9093),
        Duration::from_millis(200),
        Duration::from_secs(60),
    );

    let interest = svc
        .acquire(test_env_id(), test_resource_name(), 100, 0, None)
        .await;

    // Prime the slot: acquire inserts a Lost placeholder; phase 4 of the
    // first renew_all does the initial acquire_quota_lease.
    svc.renew_all().await;

    // Enqueue two waiters directly to avoid ordering races.
    let (tx_a, rx_a) = watch::channel(WaiterState::default());
    let (tx_b, rx_b) = watch::channel(WaiterState::default());
    {
        let key: ResourceKey = (interest.environment_id, interest.resource_name.clone());
        let slot_mutex = svc.get_slot(&key).await.unwrap();
        let mut slot = slot_mutex.inner.lock().await;
        // Low priority: credit=0, amount=20 → priority 0.0
        slot.waiters.push(Waiter::with_credit(20, 0, tx_a));
        // High priority: credit=1000, amount=20 → priority 50.0
        slot.waiters.push(Waiter::with_credit(20, 1000, tx_b));
    }

    svc.renew_all().await;

    // B (high priority) should be granted.
    let result_b = rx_b.borrow().outcome;
    assert_matches!(
        result_b,
        WaiterOutcome::Available,
        "high-priority waiter should be granted"
    );

    // A is still waiting (only 10 units left after B took 20 of 30).
    // It stays in the queue — sender not yet dropped.
    assert_matches!(rx_a.borrow().outcome, WaiterOutcome::Pending);
}

#[test]
fn expired_bounded_dispatch_preserves_pending_demand_after_underuse() {
    runtime_with_paused_time().block_on(async {
        let rid = test_resource_definition_id();
        let mock = Arc::new(
            MockShardManager::new()
                .with_acquire(Ok(bounded_lease(rid, 1, 10)))
                .with_renew_fn(move |_, _, _| Ok(bounded_lease(rid, 2, 10))),
        );
        let svc = GrpcQuotaService::new_inner(
            mock.clone(),
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::ZERO,
            Duration::from_secs(60),
        );
        let env = test_env_id();
        let name = test_resource_name();
        let mut holder = svc.acquire(env, name.clone(), 10, 0, None).await;
        let mut waiter = svc.acquire(env, name, 10, 0, None).await;
        let ReserveResult::Ok(held) = svc.try_reserve(&mut holder, 8).await else {
            panic!("expected a reservation on the live grant");
        };
        *mock.batch_error.lock().unwrap() =
            Some(ShardManagerError::ConversionError("batch failed".into()));
        let mut queued = Box::pin(svc.try_reserve(&mut waiter, 6));
        assert!(futures::poll!(&mut queued).is_pending());
        tokio::time::advance(Duration::from_millis(150)).await;
        svc.commit(&mut holder, held, 3).await;

        *mock.batch_error.lock().unwrap() = None;
        tokio::time::advance(Duration::from_millis(851)).await;
        tokio::task::yield_now().await;
        let calls = mock.renewed();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            (
                calls[0].resource_definition_id,
                calls[0].epoch,
                calls[0].unused
            ),
            (rid, 1, 7)
        );
        assert_matches!(
            calls[0].pending_reservations.as_slice(),
            [PendingReservation { amount: 6, .. }]
        );
        assert_matches!(queued.await, ReserveResult::Ok(_));
    });
}

#[test]
fn bounded_dispatch_checks_expiry_for_each_waiter() {
    struct ReachDeadline;

    impl std::task::Wake for ReachDeadline {
        fn wake(self: Arc<Self>) {
            let mut advance = std::pin::pin!(tokio::time::advance(Duration::from_millis(1)));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            // advance sets the paused clock before yielding.
            assert!(std::future::Future::poll(advance.as_mut(), &mut cx).is_pending());
        }
    }

    runtime_with_paused_time().block_on(async {
        for threshold in [Duration::ZERO, Duration::from_secs(60)] {
            let rid = test_resource_definition_id();
            let mut initial = bounded_lease(rid, 1, 10);
            let deadline = Instant::now() + Duration::from_millis(1);
            if let QuotaLease::Bounded { expires_at, .. } = &mut initial {
                *expires_at = deadline.into_std();
            }
            let mock = Arc::new(
                MockShardManager::new()
                    .with_acquire(Ok(initial))
                    .with_renew_fn(move |_, _, _| Ok(bounded_lease(rid, 2, 10))),
            );
            let svc = GrpcQuotaService::new_inner(
                mock,
                ExecutorEndpoint::without_advertised_ip(9093),
                Duration::ZERO,
                threshold,
            );
            let mut interest = svc
                .acquire(test_env_id(), test_resource_name(), 10, 0, None)
                .await;
            let ReserveResult::Ok(held) = svc.try_reserve(&mut interest, 8).await else {
                panic!("expected a reservation before expiry");
            };
            let (first_tx, mut first_rx) = watch::channel(WaiterState::default());
            let (later_tx, later_rx) = watch::channel(WaiterState::default());
            let waker = std::task::Waker::from(Arc::new(ReachDeadline));
            let mut cx = std::task::Context::from_waker(&waker);
            let mut changed = Box::pin(first_rx.changed());
            assert!(std::future::Future::poll(changed.as_mut(), &mut cx).is_pending());
            {
                let key = (interest.environment_id, interest.resource_name.clone());
                let entry = svc.get_slot(&key).await.unwrap();
                let mut slot = entry.inner.lock().await;
                slot.waiters.push(Waiter::with_credit(5, 0, later_tx));
                slot.waiters.push(Waiter::with_credit(1, 10, first_tx));
            }
            assert_eq!(Instant::now() + Duration::from_millis(1), deadline);
            svc.commit(&mut interest, held, 0).await;
            assert_eq!(Instant::now(), deadline);
            drop(changed);
            assert_matches!(first_rx.borrow().outcome, WaiterOutcome::Available);
            assert_matches!(later_rx.borrow().outcome, WaiterOutcome::Pending);
            assert!(later_rx.borrow().inline_deadline.is_none());

            svc.renew_all().await;
            assert_matches!(later_rx.borrow().outcome, WaiterOutcome::Available);
        }
    });
}

#[test]
fn cancelled_waiter_leaves_budget_for_survivors_in_the_same_dispatch() {
    struct CancelWaiter(StdMutex<Option<watch::Receiver<WaiterState>>>);

    impl std::task::Wake for CancelWaiter {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.lock().unwrap().take();
        }
    }

    runtime_with_paused_time().block_on(async {
        let rid = test_resource_definition_id();
        let mock = Arc::new(
            MockShardManager::new()
                .with_acquire(Ok(bounded_lease_with_total(rid, 1, 0, 13)))
                .with_renew_fn(move |_, epoch, _| Ok(bounded_lease(rid, epoch + 1, 13))),
        );
        let svc = GrpcQuotaService::new_inner(
            mock.clone(),
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::from_millis(200),
            Duration::from_secs(60),
        );
        let interest = svc
            .acquire(test_env_id(), test_resource_name(), 13, 0, None)
            .await;
        svc.renew_all().await;

        let (first_tx, mut first_rx) = watch::channel(WaiterState::default());
        let (later_tx, later_rx) = watch::channel(WaiterState::default());
        let (survivor_tx, survivor_rx) = watch::channel(WaiterState::default());
        let cancel = Arc::new(CancelWaiter(StdMutex::new(Some(later_rx))));
        let mut changed = Box::pin(first_rx.changed());
        {
            // The first notification cancels a later waiter before its turn.
            let waker = std::task::Waker::from(cancel.clone());
            let mut cx = std::task::Context::from_waker(&waker);
            assert!(std::future::Future::poll(changed.as_mut(), &mut cx).is_pending());

            let key = (interest.environment_id, interest.resource_name.clone());
            let entry = svc.get_slot(&key).await.unwrap();
            let mut slot = entry.inner.lock().await;
            slot.waiters.push(Waiter::with_credit(5, 0, later_tx));
            slot.waiters.push(Waiter::with_credit(1, 10, first_tx));
            slot.waiters
                .push(Waiter::with_credit(12, -100, survivor_tx));
        }

        svc.renew_all().await;
        drop(changed);
        assert_matches!(first_rx.borrow().outcome, WaiterOutcome::Available);
        assert!(
            cancel.0.lock().unwrap().is_none(),
            "the later waiter was cancelled"
        );
        assert_matches!(survivor_rx.borrow().outcome, WaiterOutcome::Available);

        svc.renew_all().await;
        let calls = mock.renewed();
        assert_eq!(calls.len(), 2);
        assert_eq!((calls[1].resource_definition_id, calls[1].epoch), (rid, 2));
        assert_eq!(
            calls[1].unused, 13,
            "neither notification spends allocation before the caller claims it"
        );
    });
}

#[test]
async fn spawned_waiter_granted_by_renew_all() {
    let rid = test_resource_definition_id();
    // Acquire gives 0 allocation, 100 available globally — so the
    // waiter enters the queue. Renewal brings 50 allocation.
    let mock = Arc::new(
        MockShardManager::new()
            .with_acquire(Ok(bounded_lease_with_total(rid, 1, 0, 100)))
            .with_renew_fn(move |_, _, _| Ok(bounded_lease_with_distant_expiry(rid, 2, 50, 50))),
    );
    let svc = GrpcQuotaService::new_inner(
        mock.clone(),
        ExecutorEndpoint::without_advertised_ip(9093),
        Duration::from_millis(200),
        Duration::from_secs(60),
    );

    let interest = svc
        .acquire(test_env_id(), test_resource_name(), 100, 0, None)
        .await;

    // Spawn try_reserve — it will block because allocation = 0.
    let svc2 = svc.clone();
    let mut interest2 = interest.clone();
    let task = tokio::spawn(async move { svc2.try_reserve(&mut interest2, 30).await });

    // Wait until either the task completes (notify_demand served it inline)
    // or the waiter is in the queue (needs renew_all to serve it).
    let key: ResourceKey = (interest.environment_id, interest.resource_name.clone());
    let needs_renew = loop {
        tokio::task::yield_now().await;
        if task.is_finished() {
            break false;
        }
        if let Some(slot_mutex) = svc.get_slot(&key).await
            && !slot_mutex.inner.lock().await.waiters.is_empty()
        {
            break true;
        }
    };

    if needs_renew {
        svc.renew_all().await;
    }

    let result = task.await.unwrap();
    assert_matches!(
        result,
        ReserveResult::Ok(Reservation::Bounded { reserved: 30, .. })
    );
}

#[test]
async fn spawned_waiter_rejected_by_renew_all() {
    let rid = test_resource_definition_id();
    // Acquire: total_available = 100 → waiter can enter queue.
    // Renewal: total_available = 5, slow rate (1/hour) →
    //          estimated wait = 5 × 3600s >> 60s threshold → reject.
    let mock = Arc::new(
        MockShardManager::new()
            .with_acquire(Ok(bounded_lease_with_total(rid, 1, 0, 100)))
            .with_renew_fn(move |_, _, _| Ok(slow_rate_lease_with_total(rid, 2, 0, 5))),
    );
    let svc = GrpcQuotaService::new_inner(
        mock.clone(),
        ExecutorEndpoint::without_advertised_ip(9093),
        Duration::from_millis(200),
        Duration::from_secs(60),
    );

    let interest = svc
        .acquire(test_env_id(), test_resource_name(), 100, 0, None)
        .await;

    // Spawn try_reserve — enters the queue because allocation = 0.
    let svc2 = svc.clone();
    let mut interest2 = interest.clone();
    let task = tokio::spawn(async move { svc2.try_reserve(&mut interest2, 10).await });

    let key: ResourceKey = (interest.environment_id, interest.resource_name.clone());
    let needs_renew = loop {
        tokio::task::yield_now().await;
        if task.is_finished() {
            break false;
        }
        if let Some(slot_mutex) = svc.get_slot(&key).await
            && !slot_mutex.inner.lock().await.waiters.is_empty()
        {
            break true;
        }
    };

    if needs_renew {
        svc.renew_all().await;
    }

    let result = task.await.unwrap();
    assert_matches!(
        result,
        ReserveResult::InsufficientAllocation {
            estimated_wait_nanos: Some(_),
            ..
        }
    );
}

#[test]
async fn waiter_served_on_commit_without_renewal() {
    let rid = test_resource_definition_id();
    // Allocation = 50, all consumed up front.
    let mock =
        MockShardManager::new().with_acquire(Ok(bounded_lease_with_distant_expiry(rid, 1, 50, 50)));
    let svc = make_service(mock);
    let mut interest = svc
        .acquire(test_env_id(), test_resource_name(), 100, 0, None)
        .await;

    // Drain the allocation.
    let big_reservation = match svc.try_reserve(&mut interest, 50).await {
        ReserveResult::Ok(r) => r,
        other => panic!("Expected Ok, got {:?}", other),
    };

    // Enqueue a waiter for 20 units.
    let (tx, rx) = watch::channel(WaiterState::default());
    {
        let key: ResourceKey = (interest.environment_id, interest.resource_name.clone());
        let slot_mutex = svc.get_slot(&key).await.unwrap();
        let mut slot = slot_mutex.inner.lock().await;
        slot.waiters.push(Waiter::with_credit(20, 0, tx));
    }

    // Commit with underuse — 30 units credited back. No renewal needed.
    svc.commit(&mut interest, big_reservation, 20).await;

    // Waiter should be resolved immediately.
    let result = rx.borrow().outcome;
    assert!(
        matches!(result, WaiterOutcome::Available),
        "got {:?}",
        result
    );
}

#[test]
async fn credit_debited_on_immediate_grant() {
    for (initial_credit, expected_credit) in [(10_000, 9_970), (500, 470)] {
        let rid = test_resource_definition_id();
        let mock = MockShardManager::new()
            .with_acquire(Ok(bounded_lease_with_distant_expiry(rid, 1, 100, 100)));
        let svc = make_service(mock);

        let mut interest = svc
            .acquire(
                test_env_id(),
                test_resource_name(),
                100,
                initial_credit,
                None,
            )
            .await;
        if initial_credit < interest.max_credit {
            // At the cap accrual cannot change credit; below it, disable accrual.
            interest.credit_rate = 0.0;
        }

        let result = svc.try_reserve(&mut interest, 30).await;
        assert_matches!(
            result,
            ReserveResult::Ok(Reservation::Bounded { reserved: 30, .. })
        );

        assert_eq!(interest.last_credit_value, expected_credit);
    }
}

#[test]
async fn credit_back_on_underuse_commit() {
    let rid = test_resource_definition_id();
    let mock = MockShardManager::new()
        .with_acquire(Ok(bounded_lease_with_distant_expiry(rid, 1, 100, 100)));
    let svc = make_service(mock);

    let mut interest = svc
        .acquire(test_env_id(), test_resource_name(), 100, 0, None)
        .await;

    let reservation = match svc.try_reserve(&mut interest, 50).await {
        ReserveResult::Ok(r) => r,
        other => panic!("{:?}", other),
    };

    let credit_after_reserve = interest.current_credit();

    // Used only 10 of 50 reserved — 40 should be credited back.
    svc.commit(&mut interest, reservation, 10).await;

    // Credit after commit should be higher than after reserve.
    assert!(
        interest.last_credit_value > credit_after_reserve,
        "expected credit to increase: before={credit_after_reserve}, after={}",
        interest.last_credit_value
    );
    // Specifically: credited back 40 (on top of whatever time accrued).
    assert!(interest.last_credit_value >= credit_after_reserve + 40);
}

#[test]
fn credit_not_back_on_epoch_mismatch_commit() {
    runtime_with_paused_time().block_on(async {
        let rid = test_resource_definition_id();
        let mock = MockShardManager::new()
            .with_acquire(Ok(bounded_lease(rid, 1, 100)))
            .with_renew_fn(move |_, _, _| Ok(bounded_lease(rid, 2, 200)));
        let svc = make_service(mock);

        let mut interest = svc
            .acquire(test_env_id(), test_resource_name(), 100, 0, None)
            .await;

        let reservation = match svc.try_reserve(&mut interest, 50).await {
            ReserveResult::Ok(r) => r,
            other => panic!("{:?}", other),
        };
        let credit_after_reserve = interest.last_credit_value;

        // Renewal bumps the epoch.
        svc.renew_all().await;

        // Commit with underuse but stale epoch — no credit back.
        svc.commit(&mut interest, reservation, 10).await;

        // Credit should be unchanged (modulo time accrual, which we ignore
        // by comparing the snapshot value directly).
        assert_eq!(
            interest.last_credit_value, credit_after_reserve,
            "credit should not change on epoch-mismatch commit"
        );
    });
}

#[test]
async fn priority_reflects_time_in_queue() {
    let rid = test_resource_definition_id();
    // Renewal gives 20 units — enough for one 20-unit waiter.
    let mock = Arc::new(
        MockShardManager::new()
            .with_acquire(Ok(bounded_lease_with_total(rid, 1, 0, 100)))
            .with_renew_fn(move |_, _, _| Ok(bounded_lease_with_distant_expiry(rid, 2, 20, 20))),
    );
    let svc = GrpcQuotaService::new_inner(
        mock.clone(),
        ExecutorEndpoint::without_advertised_ip(9093),
        Duration::from_millis(200),
        Duration::from_secs(60),
    );

    let interest = svc
        .acquire(test_env_id(), test_resource_name(), 100, 0, None)
        .await;

    // Prime the slot: acquire inserts a Lost placeholder; phase 4 of the
    // first renew_all does the initial acquire_quota_lease.
    svc.renew_all().await;

    // Waiter A: high initial credit (1000), just arrived.
    let (tx_a, rx_a) = watch::channel(WaiterState::default());
    // Waiter B: low initial credit (-500) but been waiting 200ms
    // (credit_rate = 100 * 0.1 = 10/ms → accrues 2000 credits in 200ms).
    let (tx_b, rx_b) = watch::channel(WaiterState::default());
    {
        let key: ResourceKey = (interest.environment_id, interest.resource_name.clone());
        let slot_mutex = svc.get_slot(&key).await.unwrap();
        let mut slot = slot_mutex.inner.lock().await;
        slot.waiters.push(Waiter::with_credit(20, 1000, tx_a));
        // Simulate 200ms wait by backdating last_credit_value_at.
        slot.waiters.push(Waiter {
            amount: 20,
            last_credit_value: -500,
            last_credit_value_at: jiff::Timestamp::now() - jiff::SignedDuration::from_millis(200),
            credit_rate: 10.0, // 100 * 0.1
            max_credit: 10_000,
            tx: tx_b,
        });
    }

    svc.renew_all().await;

    // B should win because its current_credit ≈ -500 + 200*10 = 1500 > A's 1000.
    let result_b = rx_b.borrow().outcome;
    assert_matches!(
        result_b,
        WaiterOutcome::Available,
        "long-waiting waiter B should be granted over A, got {:?}",
        result_b
    );
    // A stays in the queue.
    assert_matches!(rx_a.borrow().outcome, WaiterOutcome::Pending);
}

#[test]
fn cancelled_notification_keeps_allocation_available() {
    runtime_with_paused_time().block_on(async {
        for cancel_before_grant in [false, true] {
            let rid = test_resource_definition_id();
            let refill_at = Instant::now() + Duration::from_secs(1);
            let mock = Arc::new(
                MockShardManager::new()
                    .with_acquire(Ok(ten_per_second_lease(rid, 1, 0, 10)))
                    .with_renew_fn(move |_, epoch, unused| {
                        let amount = if Instant::now() < refill_at {
                            0
                        } else if epoch == 2 {
                            10
                        } else {
                            unused
                        };
                        Ok(ten_per_second_lease(rid, epoch + 1, amount, 10))
                    }),
            );
            let svc = GrpcQuotaService::new_inner(
                mock.clone(),
                ExecutorEndpoint::without_advertised_ip(9093),
                Duration::from_secs(20),
                Duration::from_secs(60),
            );
            let mut interest = svc
                .acquire(test_env_id(), test_resource_name(), 10, 0, None)
                .await;
            let mut reserve = Some(Box::pin(svc.try_reserve(&mut interest, 10)));
            assert!(futures::poll!(reserve.as_mut().unwrap()).is_pending());
            if cancel_before_grant {
                drop(reserve.take());
            }
            tokio::time::advance(Duration::from_millis(1001)).await;
            tokio::task::yield_now().await;
            if !cancel_before_grant {
                assert_eq!(
                    mock.renewed().len(),
                    2,
                    "the grant was published before cancellation"
                );
                drop(reserve.take());
            }
            drop(reserve);
            let mut next = Box::pin(svc.try_reserve(&mut interest, 10));
            assert_matches!(
                futures::poll!(&mut next),
                std::task::Poll::Ready(ReserveResult::Ok(Reservation::Bounded {
                    reserved: 10,
                    ..
                }))
            );
            assert_eq!(
                mock.renewed().len(),
                2,
                "an unclaimed grant is still unused allocation"
            );
        }
    });
}

#[test]
fn cancellation_during_renewal_preserves_unclaimed_allocation() {
    runtime_with_paused_time().block_on(async {
        for periodic in [false, true] {
            let rid = test_resource_definition_id();
            let mock = Arc::new(
                MockShardManager::new()
                    .with_acquire(Ok(ten_per_second_lease(rid, 1, 0, 20)))
                    .with_renew_fn(move |_, epoch, unused| {
                        let allocation = match epoch {
                            1 => 0,
                            2 => 10,
                            _ => unused + 10,
                        };
                        Ok(ten_per_second_lease(rid, epoch + 1, allocation, 20))
                    }),
            );
            let svc = GrpcQuotaService::new_inner(
                mock.clone(),
                ExecutorEndpoint::without_advertised_ip(9093),
                Duration::from_secs(61),
                Duration::from_secs(5),
            );
            let mut first_interest = svc
                .acquire(test_env_id(), test_resource_name(), 10, 0, None)
                .await;
            let mut second_interest = first_interest.clone();
            let mut first = Box::pin(svc.try_reserve(&mut first_interest, 10));
            assert!(futures::poll!(&mut first).is_pending());
            tokio::time::advance(Duration::from_secs(1)).await;
            tokio::task::yield_now().await;
            assert_eq!(mock.renewed().len(), 2, "first waiter has been notified");

            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            *mock.renew_gate.lock().unwrap() = Some(gate.clone());
            let mut renewal = Box::pin(svc.renew_all());
            if periodic {
                assert!(futures::poll!(&mut renewal).is_pending());
            }
            let mut second = Box::pin(svc.try_reserve(&mut second_interest, 20));
            assert!(futures::poll!(&mut second).is_pending());
            assert_eq!(mock.renewed().len(), 3, "renewal has captured unused");
            drop(first);
            let completed_at = Instant::now();
            *mock.renew_gate.lock().unwrap() = None;
            gate.add_permits(1);
            let ((), result) = tokio::join!(
                async {
                    if periodic {
                        renewal.await;
                    }
                },
                second
            );
            assert_matches!(
                result,
                ReserveResult::Ok(Reservation::Bounded {
                    epoch: LeaseEpoch(4),
                    reserved: 20,
                    ..
                })
            );
            assert_eq!(Instant::now(), completed_at, "no extra refill wait");
            assert_eq!(mock.renewed()[2].unused, 10);
            assert_eq!(mock.renewed().len(), 3, "no extra refill is needed");
        }
    });
}

#[test]
fn notified_waiter_keeps_priority_across_dispatches() {
    runtime_with_paused_time().block_on(async {
        let rid = test_resource_definition_id();
        let refill_at = Instant::now() + Duration::from_secs(1);
        let mock = Arc::new(
            MockShardManager::new()
                .with_acquire(Ok(ten_per_second_lease(rid, 1, 0, 20)))
                .with_renew_fn(move |_, epoch, _| {
                    let amount = if Instant::now() >= refill_at { 10 } else { 0 };
                    Ok(ten_per_second_lease(rid, epoch + 1, amount, 20))
                }),
        );
        let svc = GrpcQuotaService::new_inner(
            mock.clone(),
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::from_secs(20),
            Duration::from_secs(5),
        );
        let mut high_interest = svc
            .acquire(test_env_id(), test_resource_name(), 100, 1000, None)
            .await;
        let mut low_interest = high_interest.clone();
        low_interest.last_credit_value = -1000;
        let mut high = Box::pin(svc.try_reserve(&mut high_interest, 10));
        assert!(futures::poll!(&mut high).is_pending());
        let mut low = Box::pin(svc.try_reserve(&mut low_interest, 10));
        assert!(futures::poll!(&mut low).is_pending());
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(
            futures::poll!(&mut low).is_pending(),
            "a second dispatch must not offer the high-priority waiter's allocation again"
        );
        assert_matches!(
            futures::poll!(&mut high),
            std::task::Poll::Ready(ReserveResult::Ok(Reservation::Bounded {
                epoch: LeaseEpoch(4),
                reserved: 10,
                ..
            }))
        );
        assert_eq!(mock.renewed().len(), 3);
    });
}

#[test]
fn notified_claim_obeys_original_inline_deadline() {
    runtime_with_paused_time().block_on(async {
        for unlimited in [false, true] {
            for release_before_poll in [false, true] {
                let rid = test_resource_definition_id();
                let mock = Arc::new(
                    MockShardManager::new()
                        .with_acquire(Ok(ten_per_second_lease(rid, 1, 0, 10)))
                        .with_renew_fn(move |_, epoch, _| {
                            if unlimited && epoch == 2 {
                                Ok(unlimited_lease())
                            } else {
                                let amount = if epoch == 2 { 10 } else { 0 };
                                Ok(ten_per_second_lease(rid, epoch + 1, amount, 10))
                            }
                        }),
                );
                let svc = GrpcQuotaService::new_inner(
                    mock.clone(),
                    ExecutorEndpoint::without_advertised_ip(9093),
                    Duration::from_secs(20),
                    Duration::from_secs(3),
                );
                let mut interest = svc
                    .acquire(test_env_id(), test_resource_name(), 10, 0, None)
                    .await;
                let key = (interest.environment_id, interest.resource_name.clone());
                let mut reserve = Box::pin(svc.try_reserve(&mut interest, 10));
                assert!(futures::poll!(&mut reserve).is_pending());
                tokio::time::advance(Duration::from_secs(1)).await;
                tokio::task::yield_now().await;
                assert_eq!(mock.renewed().len(), 2);
                let entry = svc.get_slot(&key).await.unwrap();
                let mut lock = Some(entry.inner.lock().await);
                assert!(futures::poll!(&mut reserve).is_pending());
                tokio::time::advance(Duration::from_secs(2)).await;
                if release_before_poll {
                    drop(lock.take());
                }
                assert_matches!(
                    futures::poll!(&mut reserve),
                    std::task::Poll::Ready(ReserveResult::InsufficientAllocation {
                        enforcement_action: EnforcementAction::Throttle,
                        ..
                    })
                );
                drop(lock);
            }
        }
    });
}

#[test]
fn expired_notification_waits_for_a_fresh_lease() {
    runtime_with_paused_time().block_on(async {
        let rid = test_resource_definition_id();
        let mock = Arc::new(
            MockShardManager::new()
                .with_acquire(Ok(ten_per_second_lease(rid, 1, 0, 10)))
                .with_renew_fn(move |_, epoch, _| {
                    if epoch == 2 {
                        Ok(bounded_lease(rid, epoch + 1, 10))
                    } else {
                        let amount = if epoch > 2 { 10 } else { 0 };
                        Ok(ten_per_second_lease(rid, epoch + 1, amount, 10))
                    }
                }),
        );
        let svc = GrpcQuotaService::new_inner(
            mock.clone(),
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::from_secs(20),
            Duration::from_secs(5),
        );
        let mut interest = svc
            .acquire(test_env_id(), test_resource_name(), 10, 0, None)
            .await;
        let mut reserve = Box::pin(svc.try_reserve(&mut interest, 10));
        assert!(futures::poll!(&mut reserve).is_pending());
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(150)).await;
        assert!(futures::poll!(&mut reserve).is_pending());
        assert_eq!(mock.renewed().len(), 2, "no immediate RPC on requeue");
        tokio::time::advance(Duration::from_millis(999)).await;
        tokio::task::yield_now().await;
        assert!(futures::poll!(&mut reserve).is_pending());
        tokio::time::advance(Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        assert_matches!(
            futures::poll!(&mut reserve),
            std::task::Poll::Ready(ReserveResult::Ok(Reservation::Bounded {
                epoch: LeaseEpoch(4),
                reserved: 10,
                ..
            }))
        );
    });
}

#[test]
fn stale_notification_keeps_original_inline_deadline() {
    runtime_with_paused_time().block_on(async {
        let rid = test_resource_definition_id();
        let mock = Arc::new(
            MockShardManager::new()
                .with_acquire(Ok(ten_per_second_lease(rid, 1, 0, 10)))
                .with_renew_fn(move |_, epoch, _| {
                    let allocation = if epoch == 2 { 10 } else { 0 };
                    Ok(ten_per_second_lease(rid, epoch + 1, allocation, 10))
                }),
        );
        let svc = GrpcQuotaService::new_inner(
            mock.clone(),
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::from_secs(61),
            Duration::from_secs(3),
        );
        let mut interest = svc
            .acquire(test_env_id(), test_resource_name(), 10, 0, None)
            .await;
        let mut first = Box::pin(svc.try_reserve(&mut interest, 10));
        assert!(futures::poll!(&mut first).is_pending());
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(mock.renewed().len(), 2);
        tokio::time::advance(Duration::from_secs(1)).await;
        svc.renew_all().await;
        assert!(futures::poll!(&mut first).is_pending(), "no double debit");
        assert_eq!(mock.renewed().len(), 3, "no immediate RPC on requeue");
        tokio::time::advance(Duration::from_millis(999)).await;
        tokio::task::yield_now().await;
        assert!(futures::poll!(&mut first).is_pending());
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_matches!(
            futures::poll!(&mut first),
            std::task::Poll::Ready(ReserveResult::InsufficientAllocation {
                estimated_wait_nanos: Some(1_000_000_000),
                ..
            })
        );
    });
}

#[test]
fn inline_deadline_completes_during_in_flight_demand(tracing: &Tracing) {
    runtime_with_paused_time().block_on(async {
        for initial_demand in [true, false] {
            let rid = test_resource_definition_id();
            let mut initial = ten_per_second_lease(rid, 1, 0, 10);
            if !initial_demand
                && let QuotaLease::Bounded {
                    total_available_amount,
                    ..
                } = &mut initial
            {
                *total_available_amount = 10;
            }
            let mock = Arc::new(
                MockShardManager::new()
                    .with_acquire(Ok(initial))
                    .with_renew_fn(move |_, epoch, _| {
                        let allocation = if initial_demand || epoch > 1 { 10 } else { 0 };
                        Ok(ten_per_second_lease(rid, epoch + 1, allocation, 10))
                    }),
            );
            let svc = GrpcQuotaService::new_inner(
                mock.clone(),
                ExecutorEndpoint::without_advertised_ip(9093),
                Duration::from_secs(20),
                Duration::from_secs(3),
            );
            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            if initial_demand {
                *mock.renew_gate.lock().unwrap() = Some(gate.clone());
            }
            let mut interest = svc
                .acquire(test_env_id(), test_resource_name(), 10, 0, None)
                .await;
            let recorder = initial_demand.then(|| crate::span_test_support::record_spans(tracing));
            let mut reserve = Box::pin(svc.try_reserve(&mut interest, 10));
            assert!(futures::poll!(&mut reserve).is_pending());
            tokio::task::yield_now().await;
            assert_eq!(mock.renewed().len(), 1);
            if !initial_demand {
                *mock.renew_gate.lock().unwrap() = Some(gate.clone());
                tokio::time::advance(Duration::from_secs(1)).await;
                tokio::task::yield_now().await;
                assert_eq!(mock.renewed().len(), 2);
            }
            let elapsed = if initial_demand { 0 } else { 1_000 };
            tokio::time::advance(Duration::from_millis(2_900 - elapsed)).await;
            assert!(futures::poll!(&mut reserve).is_pending());
            tokio::time::advance(Duration::from_millis(100)).await;
            assert_matches!(
                futures::poll!(&mut reserve),
                std::task::Poll::Ready(ReserveResult::InsufficientAllocation {
                    enforcement_action: EnforcementAction::Throttle,
                    estimated_wait_nanos: Some(1_000_000_000),
                    ..
                })
            );
            drop(reserve);
            let calls = mock.renewed().len();
            *mock.renew_gate.lock().unwrap() = None;
            gate.add_permits(1);
            tokio::task::yield_now().await;
            assert_matches!(
                svc.try_reserve(&mut interest, 10).await,
                ReserveResult::Ok(Reservation::Bounded { reserved: 10, .. })
            );
            assert_eq!(mock.renewed().len(), calls, "the started RPC must finish");
            if let Some(recorder) = recorder {
                recorder.assert_closed_span("quota_demand_renewal");
                recorder.assert_all_closed();
            }
        }
    });
}

#[test]
fn inline_timeout_keeps_rate_estimate_after_lease_loss() {
    runtime_with_paused_time().block_on(async {
        let rid = test_resource_definition_id();
        let mock = Arc::new(
            MockShardManager::new()
                .with_acquire(Ok(ten_per_second_lease(rid, 1, 0, 10)))
                .with_renew_fn(|_, _, _| Err(QuotaError::LeaseNotFound("gone".into()))),
        );
        let svc = GrpcQuotaService::new_inner(
            mock.clone(),
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::from_secs(20),
            Duration::from_secs(3),
        );
        let mut interest = svc
            .acquire(test_env_id(), test_resource_name(), 10, 0, None)
            .await;
        let mut reserve = Box::pin(svc.try_reserve(&mut interest, 10));
        assert!(futures::poll!(&mut reserve).is_pending());
        tokio::task::yield_now().await;
        assert_eq!(mock.renewed().len(), 1);
        tokio::time::advance(Duration::from_secs(3)).await;
        tokio::task::yield_now().await;
        assert_matches!(
            futures::poll!(&mut reserve),
            std::task::Poll::Ready(ReserveResult::InsufficientAllocation {
                estimated_wait_nanos: Some(1_000_000_000),
                ..
            })
        );
    });
}

#[test]
fn cancelled_unclaimed_capacity_grant_serves_queued_waiter() {
    runtime_with_paused_time().block_on(async {
        let rid = test_resource_definition_id();
        let mock = Arc::new(
            MockShardManager::new()
                .with_acquire(Ok(capacity_lease_with_total(rid, 1, 0, 20)))
                .with_renew_fn(move |_, epoch, _| {
                    Ok(capacity_lease_with_total(rid, epoch + 1, 0, 20))
                }),
        );
        let svc = GrpcQuotaService::new_inner(
            mock.clone(),
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::from_secs(61),
            Duration::from_secs(3),
        );
        let env = test_env_id();
        let mut first_interest = svc.acquire(env, test_resource_name(), 20, 0, None).await;
        let mut survivor_interest = svc.acquire(env, test_resource_name(), 20, -100, None).await;
        let mut first = Box::pin(svc.try_reserve(&mut first_interest, 10));
        assert!(futures::poll!(&mut first).is_pending());
        let mut survivor = Box::pin(svc.try_reserve(&mut survivor_interest, 10));
        assert!(futures::poll!(&mut survivor).is_pending());
        assert_eq!(mock.renewed().len(), 2);
        *mock.renew_fn.lock().unwrap() = Some(Box::new(move |_, epoch, _| {
            let mut lease = capacity_lease_with_total(rid, epoch + 1, 10, 20);
            if let QuotaLease::Bounded { expires_at, .. } = &mut lease {
                *expires_at = (Instant::now() + Duration::from_secs(120)).into_std();
            }
            Ok(lease)
        }));
        svc.renew_all().await;
        let calls = mock.renewed().len();
        assert_eq!(calls, 3);
        std::thread::scope(|scope| scope.spawn(move || drop(first)).join().unwrap());
        tokio::task::yield_now().await;
        assert_matches!(
            futures::poll!(&mut survivor),
            std::task::Poll::Ready(ReserveResult::Ok(Reservation::Bounded { reserved: 10, .. }))
        );
        assert_eq!(mock.renewed().len(), calls, "refund needs no RPC");
    });
}

#[test]
fn inline_wait_budget_is_absolute() {
    runtime_with_paused_time().block_on(async {
        for rate in [true, false] {
            let expected_wait = if rate { 2_000_000_000 } else { 0 };
            let rid = test_resource_definition_id();
            let lease = move |epoch| {
                if rate {
                    ten_per_second_lease(rid, epoch, 0, 20)
                } else {
                    capacity_lease_with_total(rid, epoch, 0, 20)
                }
            };
            let mock = Arc::new(
                MockShardManager::new()
                    .with_acquire(Ok(lease(1)))
                    .with_renew_fn(move |_, epoch, _| Ok(lease(epoch + 1))),
            );
            let svc = GrpcQuotaService::new_inner(
                mock.clone(),
                ExecutorEndpoint::without_advertised_ip(9093),
                Duration::from_secs(20),
                Duration::from_secs(3),
            );
            let mut interest = svc
                .acquire(test_env_id(), test_resource_name(), 20, 0, None)
                .await;
            let mut later_interest = interest.clone();
            let mut reserve = Box::pin(svc.try_reserve(&mut interest, 20));
            assert!(futures::poll!(&mut reserve).is_pending());
            tokio::time::advance(Duration::from_secs(1)).await;
            let mut later = Box::pin(svc.try_reserve(&mut later_interest, 20));
            assert!(futures::poll!(&mut later).is_pending());
            tokio::time::advance(Duration::from_secs(1)).await;
            tokio::task::yield_now().await;
            assert!(futures::poll!(&mut reserve).is_pending());
            let calls = mock.renewed().len();
            tokio::time::advance(Duration::from_secs(1)).await;
            tokio::task::yield_now().await;
            assert_matches!(
                futures::poll!(&mut reserve),
                std::task::Poll::Ready(ReserveResult::InsufficientAllocation {
                    estimated_wait_nanos: Some(nanos), ..
                }) if nanos == expected_wait
            );
            assert!(futures::poll!(&mut later).is_pending());
            if !rate {
                assert_eq!(mock.renewed().len(), calls);
            }
            tokio::time::advance(Duration::from_secs(1)).await;
            tokio::task::yield_now().await;
            assert_matches!(
                futures::poll!(&mut later),
                std::task::Poll::Ready(ReserveResult::InsufficientAllocation {
                    estimated_wait_nanos: Some(nanos), ..
                }) if nanos == expected_wait
            );
            let calls = mock.renewed().len();
            tokio::time::advance(Duration::from_secs(3)).await;
            tokio::task::yield_now().await;
            assert_eq!(
                mock.renewed().len(),
                calls,
                "expired waiters cannot cause more renewals"
            );
        }
    });
}

#[test]
fn request_above_rate_burst_is_rejected() {
    runtime_with_paused_time().block_on(async {
        let rid = test_resource_definition_id();
        let mock = Arc::new(
            MockShardManager::new()
                .with_acquire(Ok(ten_per_second_lease(rid, 1, 0, 10)))
                .with_renew_fn(move |_, epoch, _| Ok(ten_per_second_lease(rid, epoch + 1, 0, 10))),
        );
        let svc = GrpcQuotaService::new_inner(
            mock.clone(),
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::from_secs(20),
            Duration::from_secs(3),
        );
        let mut interest = svc
            .acquire(test_env_id(), test_resource_name(), 11, 0, None)
            .await;
        let mut reserve = Box::pin(svc.try_reserve(&mut interest, 11));
        assert_matches!(
            futures::poll!(&mut reserve),
            std::task::Poll::Ready(ReserveResult::InsufficientAllocation { .. })
        );
        assert!(mock.renewed().is_empty());
    });
}

#[test]
fn failed_multi_period_renewal_retries_after_one_period() {
    runtime_with_paused_time().block_on(async {
        let rid = test_resource_definition_id();
        let first_refill = Instant::now() + Duration::from_secs(3);
        let mock = Arc::new(
            MockShardManager::new()
                .with_acquire(Ok(ten_per_second_lease(rid, 1, 0, 30)))
                .with_renew_fn(move |_, epoch, _| {
                    let amount = if Instant::now() >= first_refill {
                        30
                    } else {
                        0
                    };
                    Ok(ten_per_second_lease(rid, epoch + 1, amount, 30))
                }),
        );
        let svc = GrpcQuotaService::new_inner(
            mock.clone(),
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::from_secs(20),
            Duration::from_secs(10),
        );
        let mut interest = svc
            .acquire(test_env_id(), test_resource_name(), 30, 0, None)
            .await;
        let mut reserve = Box::pin(svc.try_reserve(&mut interest, 30));
        assert!(futures::poll!(&mut reserve).is_pending());
        *mock.batch_error.lock().unwrap() = Some(ShardManagerError::ConversionError(
            "temporary failure".into(),
        ));
        tokio::time::advance(Duration::from_secs(3)).await;
        tokio::task::yield_now().await;
        assert!(futures::poll!(&mut reserve).is_pending());
        *mock.batch_error.lock().unwrap() = None;
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_matches!(
            futures::poll!(&mut reserve),
            std::task::Poll::Ready(ReserveResult::Ok(Reservation::Bounded { reserved: 30, .. }))
        );
    });
}

#[test]
fn shutdown_stops_new_refill_renewals_but_finishes_in_flight() {
    runtime_with_paused_time().block_on(async {
        for phase in ["sleep", "lock", "in-flight"] {
            let rid = test_resource_definition_id();
            let refill_at = Instant::now() + Duration::from_secs(1);
            let mock = Arc::new(
                MockShardManager::new()
                    .with_acquire(Ok(ten_per_second_lease(rid, 1, 0, 10)))
                    .with_renew_fn(move |_, epoch, _| {
                        let amount = if Instant::now() >= refill_at { 10 } else { 0 };
                        Ok(ten_per_second_lease(rid, epoch + 1, amount, 10))
                    }),
            );
            let shutdown = CancellationToken::new();
            let svc = GrpcQuotaService::new(
                mock.clone(),
                ExecutorEndpoint::without_advertised_ip(9093),
                QuotaServiceConfig {
                    renewal_interval: Duration::from_secs(100),
                    renewal_threshold: Duration::from_secs(20),
                    inline_wait_threshold: Duration::from_secs(60),
                },
                shutdown.clone(),
            );
            let mut interest = svc
                .acquire(test_env_id(), test_resource_name(), 10, 0, None)
                .await;
            let key = (interest.environment_id, interest.resource_name.clone());
            let entry = svc.get_slot(&key).await.unwrap();
            let mut reserve = Box::pin(svc.try_reserve(&mut interest, 10));
            assert!(futures::poll!(&mut reserve).is_pending());
            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            let lock = if phase == "lock" {
                Some(entry.inner.lock().await)
            } else {
                None
            };
            if phase == "in-flight" {
                *mock.renew_gate.lock().unwrap() = Some(gate.clone());
            }
            if phase == "sleep" {
                shutdown.cancel();
            }
            tokio::time::advance(Duration::from_millis(1001)).await;
            tokio::task::yield_now().await;
            shutdown.cancel();
            if phase == "lock" {
                tokio::task::yield_now().await;
                assert_eq!(mock.renewed().len(), 1);
                let weak = Arc::downgrade(&svc);
                drop(reserve);
                drop(svc);
                assert!(
                    weak.upgrade().is_none(),
                    "shutdown must release the service without waiting for the slot lock"
                );
                drop(lock);
                continue;
            }
            drop(lock);
            if phase == "in-flight" {
                assert_eq!(mock.renewed().len(), 2);
                gate.add_permits(1);
                tokio::task::yield_now().await;
                assert_matches!(
                    futures::poll!(&mut reserve),
                    std::task::Poll::Ready(ReserveResult::Ok(Reservation::Bounded {
                        reserved: 10,
                        ..
                    }))
                );
            } else {
                tokio::task::yield_now().await;
                assert_eq!(
                    mock.renewed().len(),
                    1,
                    "no renewal may start during shutdown ({phase})"
                );
            }
        }
    });
}

#[test]
fn shutdown_finishes_reacquisition_without_starting_a_follow_up_renewal() {
    runtime_with_paused_time().block_on(async {
        for phase in ["timed-lost", "periodic-lost", "periodic-unlimited"] {
            let periodic = phase != "timed-lost";
            let rid = test_resource_definition_id();
            let gate = Arc::new(tokio::sync::Semaphore::new(1));
            let initial = if phase == "periodic-unlimited" {
                let mut lease = unlimited_lease();
                if let QuotaLease::Unlimited { expires_at, .. } = &mut lease {
                    *expires_at = (Instant::now() - Duration::from_millis(1)).into_std();
                }
                lease
            } else {
                ten_per_second_lease(rid, 1, 0, 10)
            };
            let expected_renewals = if phase == "periodic-unlimited" { 0 } else { 1 };
            let mut mock = MockShardManager::new()
                .with_acquire(Ok(initial))
                .with_renew_fn(move |_, epoch, _| {
                    if epoch == 1 {
                        Err(QuotaError::StaleEpoch("lost grant".into()))
                    } else {
                        Ok(ten_per_second_lease(rid, epoch + 1, 10, 10))
                    }
                });
            mock.acquire_gate = Some(gate.clone());
            let mock = Arc::new(mock);
            let shutdown = CancellationToken::new();
            let svc = GrpcQuotaService::new_with_shutdown(
                mock.clone(),
                ExecutorEndpoint::without_advertised_ip(9093),
                Duration::from_secs(20),
                Duration::from_secs(5),
                shutdown.clone(),
            );
            let environment_id = test_env_id();
            let mut interest = svc
                .acquire(environment_id, test_resource_name(), 10, 0, None)
                .await;
            let mut reservation = Box::pin(svc.try_reserve(&mut interest, 10));
            assert!(futures::poll!(&mut reservation).is_pending());
            assert_eq!(mock.renewed().len(), expected_renewals);
            *mock.acquire_response.lock().unwrap() = Some(Ok(ten_per_second_lease(rid, 2, 1, 10)));
            let mut renewal = Box::pin(svc.renew_all());
            if periodic {
                assert!(futures::poll!(&mut renewal).is_pending());
            } else {
                tokio::time::advance(Duration::from_millis(1001)).await;
                tokio::task::yield_now().await;
            }
            assert_eq!(
                mock.acquire_calls.load(std::sync::atomic::Ordering::SeqCst),
                2
            );
            shutdown.cancel();
            gate.add_permits(1);
            if periodic {
                assert!(futures::poll!(&mut renewal).is_ready());
            } else {
                tokio::task::yield_now().await;
            }
            assert_eq!(mock.renewed().len(), expected_renewals, "{phase}");
            let mut other = svc
                .acquire(environment_id, test_resource_name(), 1, 0, None)
                .await;
            assert_matches!(
                svc.try_reserve(&mut other, 1).await,
                ReserveResult::Ok(Reservation::Bounded {
                    epoch: LeaseEpoch(2),
                    reserved: 1,
                    ..
                })
            );
        }
    });
}

#[test]
fn inline_waiter_renews_when_refill_is_due(tracing: &Tracing) {
    runtime_with_paused_time().block_on(async {
        let rid = test_resource_definition_id();
        let refill_at = Instant::now() + Duration::from_secs(1);
        let mock = Arc::new(
            MockShardManager::new()
                .with_acquire(Ok(bounded_lease_with_distant_expiry(rid, 1, 0, 0)))
                .with_renew_fn(move |_, epoch, _| {
                    let amount = if Instant::now() >= refill_at { 100 } else { 0 };
                    Ok(bounded_lease_with_distant_expiry(
                        rid,
                        epoch + 1,
                        amount,
                        amount,
                    ))
                }),
        );
        let svc = GrpcQuotaService::new_inner(
            mock.clone(),
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::from_secs(20),
            Duration::from_secs(60),
        );
        let mut interest = svc
            .acquire(test_env_id(), test_resource_name(), 100, 0, None)
            .await;
        let mut reservation = Box::pin(svc.try_reserve(&mut interest, 100));
        assert!(futures::poll!(&mut reservation).is_pending());
        let recorder = crate::span_test_support::record_spans(tracing);
        tokio::time::advance(Duration::from_millis(999)).await;
        assert!(futures::poll!(&mut reservation).is_pending());
        tokio::time::advance(Duration::from_millis(2)).await;
        tokio::task::yield_now().await;
        assert_matches!(
            futures::poll!(&mut reservation),
            std::task::Poll::Ready(ReserveResult::Ok(Reservation::Bounded {
                reserved: 100,
                ..
            }))
        );
        assert_eq!(mock.renewed().len(), 2);
        assert_matches!(
            mock.renewed()[1].pending_reservations.as_slice(),
            [PendingReservation { amount: 100, .. }]
        );
        recorder.assert_closed_span("quota_demand_renewal");
        recorder.assert_all_closed();
    });
}

#[test]
fn inline_refill_retries_after_error_or_caller_cancellation() {
    runtime_with_paused_time().block_on(async {
        for cancel_driver in [false, true] {
            let rid = test_resource_definition_id();
            let refill_at = Instant::now() + Duration::from_secs(1);
            let mock = Arc::new(
                MockShardManager::new()
                    .with_acquire(Ok(bounded_lease_with_distant_expiry(rid, 1, 0, 0)))
                    .with_renew_fn(move |_, epoch, _| {
                        let amount = if Instant::now() >= refill_at { 137 } else { 0 };
                        Ok(bounded_lease_with_distant_expiry(
                            rid,
                            epoch + 1,
                            amount,
                            amount,
                        ))
                    }),
            );
            let svc = GrpcQuotaService::new_inner(
                mock.clone(),
                ExecutorEndpoint::without_advertised_ip(9093),
                Duration::from_secs(20),
                Duration::from_secs(60),
            );
            let mut first_interest = svc
                .acquire(test_env_id(), test_resource_name(), 100, 0, None)
                .await;
            let mut live_interest = first_interest.clone();
            let mut first = Some(Box::pin(svc.try_reserve(&mut first_interest, 100)));
            assert!(futures::poll!(first.as_mut().unwrap()).is_pending());
            let mut live = Box::pin(svc.try_reserve(&mut live_interest, 37));
            assert!(futures::poll!(&mut live).is_pending());

            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            if cancel_driver {
                *mock.renew_gate.lock().unwrap() = Some(gate.clone());
            } else {
                *mock.batch_error.lock().unwrap() =
                    Some(ShardManagerError::ConversionError("batch failed".into()));
            }
            tokio::time::advance(Duration::from_millis(1001)).await;
            tokio::task::yield_now().await;
            assert!(futures::poll!(first.as_mut().unwrap()).is_pending());
            if cancel_driver {
                assert_eq!(
                    mock.renewed().len(),
                    3,
                    "the timed renewal must be in flight before cancellation"
                );
                drop(first.take());
                *mock.renew_gate.lock().unwrap() = None;
                gate.add_permits(1);
            } else {
                *mock.batch_error.lock().unwrap() = None;
                tokio::time::advance(Duration::from_millis(1001)).await;
            }

            tokio::task::yield_now().await;
            assert_matches!(
                futures::poll!(&mut live),
                std::task::Poll::Ready(ReserveResult::Ok(Reservation::Bounded {
                    reserved: 37,
                    ..
                }))
            );
            if cancel_driver {
                assert_eq!(mock.renewed().len(), 3, "finish the in-flight renewal");
                drop(live);
                assert_matches!(
                    svc.try_reserve(&mut live_interest, 100).await,
                    ReserveResult::Ok(Reservation::Bounded { reserved: 100, .. })
                );
            } else {
                assert_matches!(
                    futures::poll!(first.as_mut().unwrap()),
                    std::task::Poll::Ready(ReserveResult::Ok(Reservation::Bounded {
                        reserved: 100,
                        ..
                    }))
                );
            }
        }
    });
}

#[test]
fn inline_refill_renewal_omits_cancelled_demand() {
    runtime_with_paused_time().block_on(async {
        let rid = test_resource_definition_id();
        let refill_at = Instant::now() + Duration::from_secs(1);
        let mock = Arc::new(
            MockShardManager::new()
                .with_acquire(Ok(bounded_lease_with_distant_expiry(rid, 1, 0, 0)))
                .with_renew_fn(move |_, epoch, _| {
                    let amount = if Instant::now() >= refill_at { 37 } else { 0 };
                    Ok(bounded_lease_with_distant_expiry(
                        rid,
                        epoch + 1,
                        amount,
                        amount,
                    ))
                }),
        );
        let svc = GrpcQuotaService::new_inner(
            mock.clone(),
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::from_secs(20),
            Duration::from_secs(60),
        );
        let mut cancelled_interest = svc
            .acquire(test_env_id(), test_resource_name(), 100, 0, None)
            .await;
        let mut live_interest = cancelled_interest.clone();
        let mut cancelled = Box::pin(svc.try_reserve(&mut cancelled_interest, 100));
        assert!(futures::poll!(&mut cancelled).is_pending());
        let mut live = Box::pin(svc.try_reserve(&mut live_interest, 37));
        assert!(futures::poll!(&mut live).is_pending());
        drop(cancelled);

        tokio::time::advance(Duration::from_millis(1001)).await;
        tokio::task::yield_now().await;
        assert_matches!(
            futures::poll!(&mut live),
            std::task::Poll::Ready(ReserveResult::Ok(Reservation::Bounded { reserved: 37, .. }))
        );
        assert_matches!(
            mock.renewed()
                .last()
                .unwrap()
                .pending_reservations
                .as_slice(),
            [PendingReservation { amount: 37, .. }]
        );
    });
}

#[test]
fn cancelled_waiter_is_not_periodic_demand() {
    runtime_with_paused_time().block_on(async {
        let rid = test_resource_definition_id();
        let mock = Arc::new(
            MockShardManager::new()
                .with_acquire(Ok(bounded_lease_with_distant_expiry(rid, 1, 0, 0)))
                .with_renew_fn(move |_, epoch, _| {
                    Ok(bounded_lease_with_distant_expiry(rid, epoch + 1, 0, 0))
                }),
        );
        let svc = GrpcQuotaService::new_inner(
            mock.clone(),
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::from_secs(61),
            Duration::from_secs(60),
        );
        let mut interest = svc
            .acquire(test_env_id(), test_resource_name(), 100, 0, None)
            .await;
        let mut cancelled = Box::pin(svc.try_reserve(&mut interest, 100));
        assert!(futures::poll!(&mut cancelled).is_pending());
        drop(cancelled);
        let renewals = mock.renewed().len();
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            mock.renewed().len(),
            renewals,
            "a cancelled reservation must not renew at the refill"
        );

        let mut later = Box::pin(svc.try_reserve(&mut interest, 37));
        assert!(futures::poll!(&mut later).is_pending());
        assert_eq!(
            mock.renewed().len(),
            renewals + 1,
            "do not renew twice for a stale deadline"
        );
        drop(later);

        // The lease is due now, before the next refill can prune the closed sender.
        let renewals = mock.renewed().len();
        let key = (interest.environment_id, interest.resource_name.clone());
        let entry = svc.get_slot(&key).await.unwrap();
        {
            let slot = entry.inner.lock().await;
            assert_eq!(slot.waiters.len(), 1);
            assert!(slot.waiters[0].is_closed());
        }
        svc.renew_all().await;
        assert_eq!(mock.renewed().len(), renewals + 1);
        assert!(
            mock.renewed()
                .last()
                .unwrap()
                .pending_reservations
                .is_empty()
        );
    });
}

#[test]
fn inline_waiters_share_refill_deadline_and_retry() {
    runtime_with_paused_time().block_on(async {
        let rid = test_resource_definition_id();
        let refill_at = Instant::now() + Duration::from_secs(2);
        let mock = Arc::new(
            MockShardManager::new()
                .with_acquire(Ok(bounded_lease_with_distant_expiry(rid, 1, 0, 0)))
                .with_renew_fn(move |_, epoch, _| {
                    let amount = if Instant::now() >= refill_at { 137 } else { 0 };
                    Ok(bounded_lease_with_distant_expiry(
                        rid,
                        epoch + 1,
                        amount,
                        amount,
                    ))
                }),
        );
        let svc = GrpcQuotaService::new_inner(
            mock.clone(),
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::from_secs(20),
            Duration::from_secs(60),
        );
        let mut first_interest = svc
            .acquire(test_env_id(), test_resource_name(), 100, 0, None)
            .await;
        let mut later_interest = first_interest.clone();
        let mut first = Box::pin(svc.try_reserve(&mut first_interest, 100));
        assert!(futures::poll!(&mut first).is_pending());
        tokio::time::advance(Duration::from_millis(250)).await;
        let mut later = Box::pin(svc.try_reserve(&mut later_interest, 37));
        assert!(futures::poll!(&mut later).is_pending());

        tokio::time::advance(Duration::from_millis(751)).await;
        tokio::task::yield_now().await;
        assert!(futures::poll!(&mut later).is_pending());
        assert!(futures::poll!(&mut first).is_pending());
        assert_eq!(
            mock.renewed().len(),
            3,
            "one renewal at the earliest refill, even if the pool stays empty"
        );

        tokio::time::advance(Duration::from_millis(1001)).await;
        tokio::task::yield_now().await;
        assert_matches!(
            futures::poll!(&mut first),
            std::task::Poll::Ready(ReserveResult::Ok(Reservation::Bounded {
                reserved: 100,
                ..
            }))
        );
        assert_matches!(
            futures::poll!(&mut later),
            std::task::Poll::Ready(ReserveResult::Ok(Reservation::Bounded { reserved: 37, .. }))
        );
        assert_eq!(
            mock.renewed().len(),
            4,
            "the two waiters share one refill renewal"
        );
    });
}

#[test]
fn waiter_stays_queued_when_refill_is_imminent() {
    runtime_with_paused_time().block_on(async {
        let rid = test_resource_definition_id();
        // Use a call counter to return different responses on successive renewals.
        let call_count = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let call_count2 = call_count.clone();
        let svc = GrpcQuotaService::new_inner(
            Arc::new(
                MockShardManager::new()
                    .with_acquire(Ok(bounded_lease_with_total(rid, 1, 0, 5)))
                    .with_renew_fn(move |_, _, _| {
                        let n = call_count2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if n == 0 {
                            // First renewal: still insufficient, refill imminent.
                            Ok(bounded_lease_with_total(rid, 2, 0, 5))
                        } else {
                            // Second renewal: capacity available.
                            Ok(bounded_lease(rid, 3, 20))
                        }
                    }),
            ),
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::from_millis(200),
            Duration::from_secs(60),
        );

        let interest = svc
            .acquire(test_env_id(), test_resource_name(), 100, 0, None)
            .await;

        // Prime the slot: acquire inserts a Lost placeholder; phase 4 of the
        // first renew_all does the initial acquire_quota_lease.
        svc.renew_all().await;

        let (tx, rx) = watch::channel(WaiterState::default());
        {
            let key: ResourceKey = (interest.environment_id, interest.resource_name.clone());
            let slot_mutex = svc.get_slot(&key).await.unwrap();
            let mut slot = slot_mutex.inner.lock().await;
            slot.waiters.push(Waiter::with_credit(10, 0, tx));
        }

        // Second renewal (first with the waiter): total_available=5 < 10, refill imminent → stay queued.
        svc.renew_all().await;
        assert_matches!(rx.borrow().outcome, WaiterOutcome::Pending);

        // Second renewal brings 20 allocation — waiter is now served.
        svc.renew_all().await;
        assert_matches!(rx.borrow().outcome, WaiterOutcome::Available);
    });
}

#[test]
async fn waiter_rejected_when_estimated_wait_exceeds_threshold() {
    let rid = test_resource_definition_id();
    // One token/hour needs 3600s for an empty bucket, beyond the 60s inline threshold.
    let svc = GrpcQuotaService::new_inner(
        Arc::new(
            MockShardManager::new().with_acquire(Ok(slow_rate_lease_with_total(rid, 1, 0, 0))),
        ),
        ExecutorEndpoint::without_advertised_ip(9093),
        Duration::from_millis(200),
        Duration::from_secs(60),
    );

    let mut interest = svc
        .acquire(test_env_id(), test_resource_name(), 1, 0, None)
        .await;

    assert_matches!(
        svc.try_reserve(&mut interest, 1).await,
        ReserveResult::InsufficientAllocation {
            enforcement_action: EnforcementAction::Throttle,
            estimated_wait_nanos: Some(3_600_000_000_000),
        }
    );
}

#[test]
async fn waiter_rejected_immediately_when_no_refill() {
    let rid = test_resource_definition_id();
    // Capacity resource — no refill, so None → always reject.
    let svc = GrpcQuotaService::new_inner(
        Arc::new(
            MockShardManager::new()
                .with_acquire(Ok(capacity_lease_with_total(rid, 1, 0, 5)))
                .with_renew_fn(move |_, _, _| Ok(capacity_lease_with_total(rid, 2, 0, 5))),
        ),
        ExecutorEndpoint::without_advertised_ip(9093),
        Duration::from_millis(200),
        Duration::from_secs(60),
    );

    let interest = svc
        .acquire(test_env_id(), test_resource_name(), 100, 0, None)
        .await;

    let (tx, rx) = watch::channel(WaiterState::default());
    {
        let key: ResourceKey = (interest.environment_id, interest.resource_name.clone());
        let slot_mutex = svc.get_slot(&key).await.unwrap();
        let mut slot = slot_mutex.inner.lock().await;
        slot.waiters.push(Waiter::with_credit(10, 0, tx));
    }

    // No refill → always reject regardless of threshold.
    svc.renew_all().await;
    let result = rx.borrow().outcome;
    assert_matches!(
        result,
        WaiterOutcome::Insufficient {
            estimated_wait_time: None,
            ..
        }
    );
}

#[test]
fn unlimited_notification_keeps_later_bounded_deadline() {
    runtime_with_paused_time().block_on(async {
        for poll_before_deadline in [false, true] {
            for release_before_poll in [false, true] {
                let rid = test_resource_definition_id();
                let refill_at = Instant::now() + Duration::from_secs(1);
                let acquire_gate = Arc::new(tokio::sync::Semaphore::new(0));
                let mut mock = MockShardManager::new()
                    .with_acquire(Ok(unlimited_lease()))
                    .with_renew_fn(move |_, epoch, _| {
                        let amount = if Instant::now() >= refill_at { 10 } else { 0 };
                        Ok(ten_per_second_lease(rid, epoch + 1, amount, 10))
                    });
                mock.acquire_gate = Some(acquire_gate.clone());
                let mock = Arc::new(mock);
                let svc = GrpcQuotaService::new_inner(
                    mock.clone(),
                    ExecutorEndpoint::without_advertised_ip(9093),
                    Duration::from_secs(301),
                    Duration::from_secs(3),
                );
                let mut interest = svc
                    .acquire(test_env_id(), test_resource_name(), 10, 0, None)
                    .await;
                let entry = svc
                    .get_slot(&(interest.environment_id, interest.resource_name.clone()))
                    .await
                    .unwrap();
                let mut reserve = Box::pin(svc.try_reserve(&mut interest, 10));
                assert!(futures::poll!(&mut reserve).is_pending());
                acquire_gate.add_permits(1);
                tokio::task::yield_now().await;
                *mock.acquire_response.lock().unwrap() =
                    Some(Ok(ten_per_second_lease(rid, 2, 0, 10)));
                acquire_gate.add_permits(1);
                svc.renew_all().await;
                assert!(futures::poll!(&mut reserve).is_pending());
                tokio::time::advance(Duration::from_secs(1)).await;
                tokio::task::yield_now().await;
                let mut lock = Some(entry.inner.lock().await);
                if poll_before_deadline {
                    assert!(futures::poll!(&mut reserve).is_pending());
                }
                tokio::time::advance(Duration::from_secs(2)).await;
                if release_before_poll {
                    drop(lock.take());
                }
                assert_matches!(
                    futures::poll!(&mut reserve),
                    std::task::Poll::Ready(ReserveResult::InsufficientAllocation {
                        enforcement_action: EnforcementAction::Throttle,
                        ..
                    })
                );
            }
        }
    });
}

#[test]
fn notified_waiters_keep_priority_after_excess_usage() {
    runtime_with_paused_time().block_on(async {
        let rid = test_resource_definition_id();
        let refill_at = Instant::now() + Duration::from_secs(1);
        let mock = Arc::new(
            MockShardManager::new()
                .with_acquire(Ok(ten_per_second_lease(rid, 1, 10, 20)))
                .with_renew_fn(move |_, epoch, _| {
                    let amount = if Instant::now() >= refill_at { 20 } else { 0 };
                    Ok(ten_per_second_lease(rid, epoch + 1, amount, 20))
                }),
        );
        let svc = GrpcQuotaService::new_inner(
            mock,
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::from_secs(20),
            Duration::from_secs(5),
        );
        let mut holder = svc
            .acquire(test_env_id(), test_resource_name(), 100, 0, None)
            .await;
        let ReserveResult::Ok(held) = svc.try_reserve(&mut holder, 10).await else {
            panic!("expected the initial reservation");
        };
        let mut high_interest = holder.clone();
        high_interest.last_credit_value = 1000;
        let mut low_interest = holder.clone();
        low_interest.last_credit_value = -1000;
        let mut high = Box::pin(svc.try_reserve(&mut high_interest, 10));
        let mut low = Box::pin(svc.try_reserve(&mut low_interest, 10));
        assert!(futures::poll!(&mut high).is_pending());
        assert!(futures::poll!(&mut low).is_pending());
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        svc.commit(&mut holder, held, 20).await;
        assert!(
            futures::poll!(&mut low).is_pending(),
            "excess usage leaves only the higher-priority allocation"
        );
        assert_matches!(futures::poll!(&mut high), std::task::Poll::Ready(ReserveResult::Ok(
            Reservation::Bounded { resource_definition_id, reserved: 10, .. }
        )) if resource_definition_id == rid);
    });
}

#[test]
fn invalidated_notification_reports_non_rate_and_lost_demand() {
    runtime_with_paused_time().block_on(async {
        for (lost, redispatch) in [(false, false), (false, true), (true, false), (true, true)] {
            let rid = test_resource_definition_id();
            let refill_at = Instant::now() + Duration::from_secs(1);
            let mock = Arc::new(
                MockShardManager::new()
                    .with_acquire(Ok(ten_per_second_lease(rid, 1, 0, 10)))
                    .with_renew_fn(move |_, epoch, _| {
                        let amount = if Instant::now() >= refill_at { 10 } else { 0 };
                        Ok(ten_per_second_lease(rid, epoch + 1, amount, 10))
                    }),
            );
            let svc = GrpcQuotaService::new_inner(
                mock.clone(),
                ExecutorEndpoint::without_advertised_ip(9093),
                Duration::from_secs(20),
                Duration::from_secs(5),
            );
            let mut interest = svc
                .acquire(test_env_id(), test_resource_name(), 10, 0, None)
                .await;
            let key = (interest.environment_id, interest.resource_name.clone());
            let mut reserve = Box::pin(svc.try_reserve(&mut interest, 10));
            assert!(futures::poll!(&mut reserve).is_pending());
            tokio::time::advance(Duration::from_secs(1)).await;
            tokio::task::yield_now().await;
            let calls = mock.renewed().len();
            *mock.acquire_response.lock().unwrap() =
                Some(Ok(capacity_lease_with_total(rid, 10, 10, 10)));
            *mock.renew_fn.lock().unwrap() = Some(Box::new(move |_, epoch, _| {
                if epoch == 3 && lost {
                    Err(QuotaError::StaleEpoch("lost grant".into()))
                } else {
                    let amount = if epoch == 3 { 0 } else { 10 };
                    Ok(capacity_lease_with_total(rid, epoch + 1, amount, 10))
                }
            }));
            let entry = svc.get_slot(&key).await.unwrap();
            {
                let mut slot = entry.inner.lock().await;
                svc.notify_demand(&key, &mut slot).await;
                if redispatch {
                    svc.process_waiters(&mut slot, &key);
                }
            }
            assert!(futures::poll!(&mut reserve).is_pending());
            tokio::task::yield_now().await;
            assert_matches!(futures::poll!(&mut reserve), std::task::Poll::Ready(ReserveResult::Ok(
                Reservation::Bounded { resource_definition_id, reserved: 10, .. }
            )) if resource_definition_id == rid);
            assert_eq!(
                Instant::now(),
                refill_at,
                "recovery does not wait for a periodic pass"
            );
            assert_eq!(mock.renewed().len(), calls + if lost { 1 } else { 2 });
        }
    });
}

#[test]
fn refill_recovery_survives_rate_to_capacity_replacement() {
    runtime_with_paused_time().block_on(async {
        let rid = test_resource_definition_id();
        let started = Instant::now();
        let replaced = StdMutex::new(false);
        let mock = Arc::new(
            MockShardManager::new()
                .with_acquire(Ok(ten_per_second_lease(rid, 1, 0, 20)))
                .with_renew_fn(move |_, epoch, _| {
                    let elapsed = Instant::now() - started;
                    if elapsed < Duration::from_secs(2) {
                        let amount = if elapsed < Duration::from_secs(1) {
                            0
                        } else {
                            10
                        };
                        Ok(ten_per_second_lease(rid, epoch + 1, amount, 20))
                    } else {
                        let amount = if std::mem::replace(&mut *replaced.lock().unwrap(), true) {
                            20
                        } else {
                            0
                        };
                        Ok(capacity_lease_with_total(rid, epoch + 1, amount, 20))
                    }
                }),
        );
        let svc = GrpcQuotaService::new_inner(
            mock,
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::from_secs(20),
            Duration::from_secs(5),
        );
        let mut first_interest = svc
            .acquire(test_env_id(), test_resource_name(), 100, 1000, None)
            .await;
        let mut later_interest = first_interest.clone();
        later_interest.last_credit_value = -1000;
        let mut first = Box::pin(svc.try_reserve(&mut first_interest, 10));
        let mut later = Box::pin(svc.try_reserve(&mut later_interest, 10));
        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut later).is_pending());
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert_matches!(
            futures::poll!(&mut first),
            std::task::Poll::Ready(ReserveResult::Ok(_))
        );
        assert_matches!(
            futures::poll!(&mut later),
            std::task::Poll::Ready(ReserveResult::Ok(_))
        );
        assert_eq!(Instant::now() - started, Duration::from_secs(2));
    });
}

#[test]
async fn unlimited_reservation_accepts_saturated_saved_credit() {
    let svc = make_service(MockShardManager::new().with_acquire(Ok(unlimited_lease())));
    let past = jiff::Timestamp::now() - jiff::SignedDuration::from_millis(1000);
    let mut interest = svc
        .acquire(
            test_env_id(),
            test_resource_name(),
            u64::MAX,
            i64::MAX,
            Some(past),
        )
        .await;
    assert_matches!(
        svc.try_reserve(&mut interest, 1).await,
        ReserveResult::Ok(Reservation::Unlimited)
    );
}

#[test]
fn estimated_wait_already_satisfied() {
    use golem_common::model::quota::ResourceRateLimit;
    let limit = ResourceLimit::Rate(ResourceRateLimit {
        value: 100,
        period: TimePeriod::Second,
        max: 100,
    });
    assert_eq!(
        GrpcQuotaService::estimated_wait(50, 100, &limit),
        Some(Duration::ZERO)
    );
}

#[test]
fn estimated_wait_one_refill() {
    use golem_common::model::quota::ResourceRateLimit;
    // deficit = 10, tokens/refill = 100 → 1 refill → 1 second
    let limit = ResourceLimit::Rate(ResourceRateLimit {
        value: 100,
        period: TimePeriod::Second,
        max: 100,
    });
    assert_eq!(
        GrpcQuotaService::estimated_wait(90, 80, &limit),
        Some(Duration::from_secs(1))
    );
}

#[test]
fn estimated_wait_multiple_refills() {
    use golem_common::model::quota::ResourceRateLimit;
    // deficit = 250, tokens/refill = 100 → 3 refills → 3 minutes
    let limit = ResourceLimit::Rate(ResourceRateLimit {
        value: 100,
        period: TimePeriod::Minute,
        max: 1000,
    });
    assert_eq!(
        GrpcQuotaService::estimated_wait(350, 100, &limit),
        Some(Duration::from_mins(3))
    );
}

#[test]
fn estimated_wait_capacity_resource_returns_none() {
    use golem_common::model::quota::ResourceCapacityLimit;
    let limit = ResourceLimit::Capacity(ResourceCapacityLimit { value: 100 });
    assert_eq!(GrpcQuotaService::estimated_wait(200, 50, &limit), None);
}

#[test]
fn estimated_wait_concurrency_resource_returns_none() {
    use golem_common::model::quota::ResourceConcurrencyLimit;
    let limit = ResourceLimit::Concurrency(ResourceConcurrencyLimit { value: 10 });
    assert_eq!(GrpcQuotaService::estimated_wait(20, 5, &limit), None);
}

#[test]
async fn dead_bounded_lease_is_released() {
    let rid = test_resource_definition_id();
    let mock = Arc::new(
        MockShardManager::new()
            .with_acquire(Ok(bounded_lease_with_distant_expiry(rid, 1, 100, 100))),
    );
    let svc = GrpcQuotaService::new_inner(
        mock.clone(),
        ExecutorEndpoint::without_advertised_ip(9093),
        Duration::from_millis(200),
        Duration::from_secs(60),
    );

    let mut interest = svc
        .acquire(test_env_id(), test_resource_name(), 100, 0, None)
        .await;
    // Consume some allocation so unused = 70 on release.
    let _ = svc.try_reserve(&mut interest, 30).await;
    drop(interest);

    svc.renew_all().await;

    let releases = mock.releases();
    assert_eq!(releases.len(), 1);
    assert_eq!(releases[0].0, rid);
    assert_eq!(releases[0].1, 1); // epoch
    assert_eq!(releases[0].2, 70); // unused
}

/// Every quota call names the executor at the endpoint the service was initialized with, so
/// the shard manager resolves the same address as for the shard lease.
#[test]
async fn every_quota_call_carries_the_advertised_endpoint() {
    let rid = test_resource_definition_id();
    let mock = Arc::new(
        MockShardManager::new()
            .with_acquire(Ok(bounded_lease_with_distant_expiry(rid, 1, 100, 100)))
            .with_renew_fn(move |_, _, _| Ok(bounded_lease_with_distant_expiry(rid, 2, 200, 200))),
    );
    let advertised = ExecutorEndpoint {
        port: 9093,
        advertised_ip: Some("fdaa:0:1:a7b::2".parse().unwrap()),
    };
    let svc = GrpcQuotaService::new_inner(
        mock.clone(),
        advertised,
        Duration::from_millis(200),
        Duration::from_secs(60),
    );

    let mut interest = svc
        .acquire(test_env_id(), test_resource_name(), 100, 0, None)
        .await;
    // More than the acquired allocation, so the reservation renews the lease.
    assert_matches!(
        svc.try_reserve(&mut interest, 200).await,
        ReserveResult::Ok(Reservation::Bounded { epoch, .. }) if epoch == LeaseEpoch(2)
    );
    drop(interest);
    svc.renew_all().await;

    let calls = mock.endpoints();
    for rpc in ["acquire", "renew", "release"] {
        assert!(
            calls.iter().any(|(called, _)| *called == rpc),
            "no {rpc} call in {calls:?}"
        );
    }
    assert!(
        calls.iter().all(|(_, endpoint)| *endpoint == advertised),
        "{calls:?}"
    );
}

#[test]
fn live_lease_is_not_released() {
    runtime_with_paused_time().block_on(async {
        let rid = test_resource_definition_id();
        let mock = Arc::new(
            MockShardManager::new()
                .with_acquire(Ok(bounded_lease(rid, 1, 100)))
                .with_renew_fn(move |_, _, _| Ok(bounded_lease(rid, 2, 200))),
        );
        let svc = GrpcQuotaService::new_inner(
            mock.clone(),
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::from_millis(200),
            Duration::from_secs(60),
        );

        let interest = svc
            .acquire(test_env_id(), test_resource_name(), 100, 0, None)
            .await;
        svc.renew_all().await;

        assert!(mock.releases().is_empty());
        // Lease was renewed — new epoch 2, allocation 200.
        let mut interest = interest;
        assert_matches!(
            svc.try_reserve(&mut interest, 200).await,
            ReserveResult::Ok(Reservation::Bounded { epoch, .. }) if epoch == LeaseEpoch(2)
        );
    });
}

#[test]
async fn acquire_with_previous_credit_at_sets_baseline() {
    let rid = test_resource_definition_id();
    let mock = MockShardManager::new().with_acquire(Ok(bounded_lease(rid, 1, 100)));
    let svc = make_service(mock);

    // Set credit baseline 1000ms in the past with credit_rate=10/ms.
    // Expected current_credit = min(max, -100 + 1000 * 10) = min(10000, 9900) = 9900.
    let past = jiff::Timestamp::now() - jiff::SignedDuration::from_millis(1000);
    let interest = svc
        .acquire(test_env_id(), test_resource_name(), 100, -100, Some(past))
        .await;

    // Credit should reflect ~1000ms of accrual from the past baseline.
    let credit = interest.current_credit();
    assert!(credit >= 9800, "expected credit ~9900, got {credit}");
}

#[test]
async fn lost_lease_is_reacquired_and_waiters_served() {
    let rid = test_resource_definition_id();
    let mock = Arc::new(
        MockShardManager::new()
            .with_acquire(Ok(bounded_lease(rid, 1, 50)))
            .with_renew_fn(|_, _, _| Err(QuotaError::LeaseNotFound("gone".into()))),
    );
    let svc = GrpcQuotaService::new_inner(
        mock.clone(),
        ExecutorEndpoint::without_advertised_ip(9093),
        Duration::from_millis(200),
        Duration::from_secs(60),
    );

    let interest = svc
        .acquire(test_env_id(), test_resource_name(), 100, 0, None)
        .await;
    svc.renew_all().await;
    *mock.acquire_response.lock().unwrap() =
        Some(Ok(bounded_lease_with_distant_expiry(rid, 2, 30, 30)));

    let (tx, rx) = watch::channel(WaiterState::default());
    {
        let key: ResourceKey = (interest.environment_id, interest.resource_name.clone());
        let slot_mutex = svc.get_slot(&key).await.unwrap();
        let mut slot = slot_mutex.inner.lock().await;
        slot.waiters.push(Waiter::with_credit(20, 0, tx));
    }

    // renew_all: phase 3 marks lease as Lost; phase 4 re-acquires.
    svc.renew_all().await;

    assert_matches!(rx.borrow().outcome, WaiterOutcome::Available);
}

#[test]
// A shard manager that lost its leadership refuses the renewal, but the lease itself is safe:
// the elected leader restored it from the store. Treating the refusal like `LeaseNotFound`
// would drop the lease and re-acquire it, handing the allocation back and forth on every
// failover.
fn renewal_refused_by_a_deposed_shard_manager_keeps_the_lease() {
    runtime_with_paused_time().block_on(async {
        let rid = test_resource_definition_id();
        let renewals = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let renewals_seen = renewals.clone();
        let mock = Arc::new(
            MockShardManager::new()
                .with_acquire(Ok(bounded_lease(rid, 1, 50)))
                .with_renew_fn(move |_, _, _| {
                    renewals_seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Err(QuotaError::LeadershipLost(
                        "no longer the leader".to_string(),
                    ))
                }),
        );
        let svc = GrpcQuotaService::new_inner(
            mock.clone(),
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::from_millis(200),
            Duration::from_secs(60),
        );

        let interest = svc
            .acquire(test_env_id(), test_resource_name(), 100, 0, None)
            .await;
        // The first pass acquires the lease; the second renews it, and is refused.
        svc.renew_all().await;
        svc.renew_all().await;
        assert_eq!(
            renewals.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the lease was never renewed, so the refusal was never seen"
        );

        let key: ResourceKey = (interest.environment_id, interest.resource_name.clone());
        let slot_mutex = svc.get_slot(&key).await.unwrap();
        let slot = slot_mutex.inner.lock().await;
        assert_matches!(
            &slot.lease,
            TrackedLease::Bounded(BoundedLease {
                epoch: LeaseEpoch(1),
                ..
            })
        );
        assert_eq!(
            mock.acquire_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the lease was re-acquired instead of kept"
        );
    });
}

#[test]
fn commit_on_lost_lease_is_noop() {
    runtime_with_paused_time().block_on(async {
        // Configure so that renewal fails (LeaseNotFound) but re-acquire also
        // fails, keeping the lease in Lost state through the commit.
        let svc = GrpcQuotaService::new_inner(
            Arc::new(
                MockShardManager::new()
                    .with_acquire(Err(QuotaError::LeaseNotFound("gone".to_string())))
                    .with_renew_fn(move |_, _, _| {
                        Err(QuotaError::LeaseNotFound("gone".to_string()))
                    }),
            ),
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::from_millis(200),
            Duration::from_secs(60),
        );

        // Manually insert a bounded lease so try_reserve can succeed.
        let key: ResourceKey = (test_env_id(), test_resource_name());
        let arc = Arc::new(());
        let max_credit = 100i64 * CREDIT_MAX_FACTOR;
        let interest_arc = Arc::new(());
        svc.state
            .upsert_async(
                key.clone(),
                Arc::new(LeaseEntry {
                    interest: StdMutex::new(Arc::downgrade(&interest_arc)),
                    inner: Mutex::new(LeaseInner {
                        waiters: Vec::new(),
                        grants: Default::default(),
                        debts: Default::default(),
                        next_demand: None,
                        draining: false,
                        demand_task: None,
                        lease: TrackedLease::Bounded(BoundedLease {
                            resource_definition_id: test_resource_definition_id(),
                            epoch: LeaseEpoch(1),
                            remaining: 100,
                            expires_at: Instant::now() + Duration::from_millis(150),
                            resource_limit: ResourceLimit::Rate(ResourceRateLimit {
                                value: 1000,
                                period: TimePeriod::Minute,
                                max: 1000,
                            }),
                            enforcement_action: EnforcementAction::Throttle,
                            total_available_amount: 100,
                        }),
                    }),
                }),
            )
            .await;
        let _ = arc; // keep interest alive

        let mut interest = LeaseInterest {
            environment_id: key.0,
            resource_name: key.1.clone(),
            expected_use: 100,
            last_credit_value: 0,
            last_credit_value_at: jiff::Timestamp::now(),
            credit_rate: 100.0 * CREDIT_RATE_FACTOR,
            max_credit,
            _token: interest_arc,
        };

        let reservation = match svc.try_reserve(&mut interest, 30).await {
            ReserveResult::Ok(r) => r,
            other => panic!("{:?}", other),
        };
        let credit_after_reserve = interest.last_credit_value;

        // Renew fails → lease becomes Lost. Re-acquire also fails → stays Lost.
        svc.renew_all().await;

        // Commit on a Lost lease: should not panic, should not credit back.
        svc.commit(&mut interest, reservation, 10).await;

        assert_eq!(
            interest.last_credit_value, credit_after_reserve,
            "commit on Lost lease should not modify credit"
        );
    });
}

#[test]
async fn accepting_a_grant_debits_current_credit_not_request_credit() {
    let rid = test_resource_definition_id();
    let svc = GrpcQuotaService::new_inner(
        Arc::new(
            MockShardManager::new()
                .with_acquire(Ok(bounded_lease_with_distant_expiry(rid, 1, 10, 10))),
        ),
        ExecutorEndpoint::without_advertised_ip(9093),
        Duration::ZERO,
        Duration::ZERO,
    );
    let mut interest = svc
        .acquire(test_env_id(), test_resource_name(), 10, 31, None)
        .await;
    interest.credit_rate = 0.0;
    let request = interest.clone();
    interest.credit_back(17);
    let QuotaAllocation::Granted(grant) = svc.reserve_grant(request, 4).await else {
        panic!("expected a grant");
    };
    assert_eq!(interest.last_credit_value, 48);
    let reservation = grant.accept(&mut interest);
    assert_eq!(interest.last_credit_value, 44);
    assert_matches!(reservation, Reservation::Bounded { reserved: 4, .. });
}

#[test]
async fn dropping_an_unaccepted_grant_returns_its_capacity_to_a_waiter() {
    let rid = test_resource_definition_id();
    let svc = GrpcQuotaService::new_inner(
        Arc::new(
            MockShardManager::new()
                .with_acquire(Ok(bounded_lease_with_distant_expiry(rid, 1, 10, 10))),
        ),
        ExecutorEndpoint::without_advertised_ip(9093),
        Duration::ZERO,
        Duration::from_secs(120),
    );
    let interest = svc
        .acquire(test_env_id(), test_resource_name(), 10, 0, None)
        .await;
    let QuotaAllocation::Granted(grant) = svc.reserve_grant(interest.clone(), 10).await else {
        panic!("expected the whole allocation");
    };
    let mut waiting = Box::pin(svc.reserve_grant(interest.clone(), 10));
    assert!(futures::poll!(&mut waiting).is_pending());

    drop(grant);
    let QuotaAllocation::Granted(next) = tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .expect("the returned capacity serves the waiter without a renewal")
    else {
        panic!("expected the returned capacity");
    };
    assert_matches!(
        next.disarm(),
        Reservation::Bounded {
            epoch: LeaseEpoch(1),
            reserved: 10,
            ..
        }
    );
}

#[test]
async fn renewal_waits_for_unaccepted_grants_and_reports_their_refunds() {
    let rid = test_resource_definition_id();
    let mock = Arc::new(
        MockShardManager::new()
            .with_acquire(Ok(bounded_lease_with_distant_expiry(rid, 1, 10, 10)))
            .with_renew_fn(move |_, _, _| Ok(bounded_lease_with_distant_expiry(rid, 1, 2, 10))),
    );
    let svc = GrpcQuotaService::new_inner(
        mock.clone(),
        ExecutorEndpoint::without_advertised_ip(9093),
        Duration::ZERO,
        Duration::ZERO,
    );
    let mut interest = svc
        .acquire(test_env_id(), test_resource_name(), 10, 0, None)
        .await;
    assert_matches!(
        svc.try_reserve(&mut interest, 3).await,
        ReserveResult::Ok(_)
    );
    let QuotaAllocation::Granted(dropped) = svc.reserve_grant(interest.clone(), 4).await else {
        panic!("expected the first grant");
    };
    let QuotaAllocation::Granted(late) = svc.reserve_grant(interest.clone(), 2).await else {
        panic!("expected the second grant");
    };
    let key = (interest.environment_id, interest.resource_name.clone());
    let entry = svc.get_slot(&key).await.unwrap();

    drop(dropped);
    svc.demand_renewal(&key, &mut *entry.inner.lock().await)
        .await;
    assert!(
        mock.renewed().is_empty(),
        "a renewal must not report an unaccepted grant as spent"
    );
    drop(late);
    svc.demand_renewal(&key, &mut *entry.inner.lock().await)
        .await;
    let renewals = mock.renewed();
    assert_eq!(
        (renewals[0].epoch, renewals[0].unused),
        (1, 7),
        "the renewal reports both dropped grants as unused"
    );
}

#[test]
async fn renewal_reports_a_published_grant_before_the_guest_receives_it() {
    let rid = test_resource_definition_id();
    let mock = Arc::new(
        MockShardManager::new()
            .with_acquire(Ok(bounded_lease_with_distant_expiry(rid, 1, 10, 10)))
            .with_renew_fn(move |_, _, _| Ok(bounded_lease_with_distant_expiry(rid, 2, 10, 10))),
    );
    let svc = GrpcQuotaService::new_inner(
        mock.clone(),
        ExecutorEndpoint::without_advertised_ip(9093),
        Duration::ZERO,
        Duration::ZERO,
    );
    let mut interest = svc
        .acquire(test_env_id(), test_resource_name(), 10, 0, None)
        .await;
    let QuotaAllocation::Granted(grant) = svc.reserve_grant(interest.clone(), 4).await else {
        panic!("the grant must fit");
    };
    let delivery = grant
        .protect_delivery()
        .expect("a grant from a bounded lease is refundable");
    grant.accept(&mut interest);

    // The durable debit is published; the guest has not received the terminal yet.
    let key = (interest.environment_id, interest.resource_name.clone());
    let entry = svc.get_slot(&key).await.unwrap();
    svc.demand_renewal(&key, &mut *entry.inner.lock().await)
        .await;
    let renewals = mock.renewed();
    assert_eq!(
        renewals.len(),
        1,
        "renewal does not wait for the guest to receive the terminal"
    );
    assert_eq!(
        renewals[0].unused, 6,
        "the renewal reports the published debit as spent"
    );
    drop(delivery);
}

#[test]
async fn demand_renewal_resumes_when_the_last_unaccepted_grant_settles() {
    for accept in [false, true] {
        let rid = test_resource_definition_id();
        let mock = Arc::new(
            MockShardManager::new()
                .with_acquire(Ok(bounded_lease_with_distant_expiry(rid, 1, 10, 20)))
                .with_renew_fn(move |_, _, _| {
                    Ok(bounded_lease_with_distant_expiry(rid, 2, 20, 20))
                }),
        );
        let svc = GrpcQuotaService::new_inner(
            mock.clone(),
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::ZERO,
            Duration::from_secs(1),
        );
        let mut interest = svc
            .acquire(test_env_id(), test_resource_name(), 10, 0, None)
            .await;
        let QuotaAllocation::Granted(grant) = svc.reserve_grant(interest.clone(), 4).await else {
            panic!("expected the initial grant");
        };

        let mut waiting = Box::pin(svc.reserve_grant(interest.clone(), 11));
        assert!(futures::poll!(&mut waiting).is_pending());
        tokio::task::yield_now().await;
        assert!(
            mock.renewed().is_empty(),
            "the demand renewal waits for the unaccepted grant"
        );
        if accept {
            grant.accept(&mut interest);
        } else {
            drop(grant);
        }
        let QuotaAllocation::Granted(grant) = tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .unwrap()
        else {
            panic!("expected the waiting grant after demand renewal");
        };
        assert_matches!(
            grant.accept(&mut interest),
            Reservation::Bounded {
                epoch: LeaseEpoch(2),
                reserved: 11,
                ..
            }
        );
        let renewals = mock.renewed();
        assert_eq!(renewals.len(), 1);
        assert_eq!(renewals[0].unused, if accept { 6 } else { 10 });
    }
}

#[test]
async fn prepared_commit_holds_no_lease_and_publishes_or_abandons_refunds_and_debt() {
    // The lease has 2 left after the reservation of 2. A refund of 1 lets a probe of 3 fit, and a
    // debt of 1 stops a probe of 2 from fitting, only once the settlement publishes.
    for (used, publish, probe_amount, granted) in [
        (1, false, 3, false),
        (1, true, 3, true),
        (3, false, 2, true),
        (3, true, 2, false),
    ] {
        let rid = test_resource_definition_id();
        let mut lease = bounded_lease_with_distant_expiry(rid, 1, 4, 0);
        if let QuotaLease::Bounded {
            enforcement_action, ..
        } = &mut lease
        {
            *enforcement_action = EnforcementAction::Reject;
        }
        let svc = GrpcQuotaService::new_inner(
            Arc::new(MockShardManager::new().with_acquire(Ok(lease))),
            ExecutorEndpoint::without_advertised_ip(9093),
            Duration::ZERO,
            Duration::ZERO,
        );
        let mut interest = svc
            .acquire(test_env_id(), test_resource_name(), 4, 100, None)
            .await;
        interest.credit_rate = 0.0;
        let ReserveResult::Ok(reservation) = svc.try_reserve(&mut interest, 2).await else {
            panic!("the initial reservation must fit");
        };
        let credit_before = interest.last_credit_value;
        let mut probe_interest = interest.clone();
        let settlement = svc
            .prepare_commit(interest.clone(), reservation, used)
            .await;
        // While the commit persists, another reserve runs against the unadjusted lease.
        let while_persisting = tokio::time::timeout(
            Duration::from_secs(2),
            svc.try_reserve(&mut probe_interest, 3),
        )
        .await
        .expect("a prepared commit does not hold the lease while it persists");
        assert_matches!(
            while_persisting,
            ReserveResult::InsufficientAllocation { .. },
            "the unadjusted lease has 2 left"
        );

        if publish {
            interest = settlement.publish();
        } else {
            drop(settlement);
        }
        let result = svc.try_reserve(&mut probe_interest, probe_amount).await;
        assert_eq!(matches!(result, ReserveResult::Ok(_)), granted);
        assert_eq!(
            interest.last_credit_value,
            credit_before + i64::from(publish && used == 1),
        );
    }
}

#[test]
async fn unobserved_grant_keeps_its_funding_lease_after_the_token_is_dropped() {
    let rid = test_resource_definition_id();
    let mock = Arc::new(
        MockShardManager::new()
            .with_acquire(Ok(bounded_lease_with_distant_expiry(rid, 1, 100, 100))),
    );
    let svc = GrpcQuotaService::new_inner(
        mock.clone(),
        ExecutorEndpoint::without_advertised_ip(9093),
        Duration::ZERO,
        Duration::from_secs(600),
    );
    let interest = svc
        .acquire(test_env_id(), test_resource_name(), 100, 0, None)
        .await;
    let QuotaAllocation::Granted(grant) = svc.reserve_grant(interest.clone(), 30).await else {
        panic!("expected a bounded grant");
    };
    let delivery = grant.protect_delivery().unwrap();
    grant.disarm();
    drop(interest);

    svc.renew_all().await;
    assert!(
        mock.releases().is_empty(),
        "an unread completion still owns its lease"
    );
    assert!(
        mock.renewed().is_empty(),
        "the funding epoch must not change before observation"
    );

    drop(delivery);
    svc.renew_all().await;
    let releases = mock.releases();
    assert_eq!(releases.len(), 1);
    assert_eq!(releases[0], (rid, 1, 70));
}

/// A service whose first lease (4 units, expiring in `expires_in`) is due for periodic renewal at
/// once, and whose renewal notifies `renewed` and returns a distant lease of 10 units. A drain of
/// that lease waits at most half of `expires_in`.
fn service_with_a_due_lease(
    expires_in: Duration,
) -> (Arc<MockShardManager>, Arc<GrpcQuotaService>, Arc<Notify>) {
    let rid = test_resource_definition_id();
    let renewed = Arc::new(Notify::new());
    let on_renew = renewed.clone();
    let mut lease = bounded_lease(rid, 1, 4);
    if let QuotaLease::Bounded { expires_at, .. } = &mut lease {
        *expires_at = (Instant::now() + expires_in).into_std();
    }
    let mock = Arc::new(
        MockShardManager::new()
            .with_acquire(Ok(lease))
            .with_renew_fn(move |_, _, _| {
                on_renew.notify_one();
                Ok(bounded_lease_with_distant_expiry(rid, 2, 10, 10))
            }),
    );
    let svc = GrpcQuotaService::new_inner(
        mock.clone(),
        ExecutorEndpoint::without_advertised_ip(9093),
        expires_in * 2,
        Duration::ZERO,
    );
    (mock, svc, renewed)
}

/// A drain that the test settles itself must not end at its deadline first.
const SETTLED_DRAIN_LEASE: Duration = Duration::from_secs(60);
/// A drain whose grants never settle ends halfway to this expiry.
const UNSETTLED_DRAIN_LEASE: Duration = Duration::from_millis(400);

#[test]
async fn a_refund_prepared_before_a_due_renewal_reaches_the_pool() {
    let (mock, svc, renewed) = service_with_a_due_lease(SETTLED_DRAIN_LEASE);
    let mut interest = svc
        .acquire(test_env_id(), test_resource_name(), 4, 0, None)
        .await;
    interest.credit_rate = 0.0;
    let ReserveResult::Ok(reservation) = svc.try_reserve(&mut interest, 2).await else {
        panic!("the reservation fits the lease of 4");
    };
    let credit_before = interest.last_credit_value;
    let settlement = svc.prepare_commit(interest, reservation, 1).await;

    // The renewal is due while the commit of 1 unit of the 2 reserved persists.
    svc.renew_all().await;
    assert!(
        mock.renewed().is_empty(),
        "the renewal must not report the lease before the prepared refund publishes"
    );

    let interest = settlement.publish();
    tokio::time::timeout(Duration::from_secs(2), renewed.notified())
        .await
        .expect("the lease renews once the refund publishes");
    let renewals = mock.renewed();
    assert_eq!(renewals.len(), 1);
    assert_eq!(
        (renewals[0].epoch, renewals[0].unused),
        (1, 3),
        "the pool gets the 2 units that were never reserved and the refunded unit"
    );
    assert_eq!(
        interest.last_credit_value,
        credit_before + 1,
        "the token gets the refunded unit as credit"
    );
}

#[test]
async fn a_due_renewal_admits_no_grant_and_serves_a_fitting_reserve_once_it_renews() {
    let (mock, svc, renewed) = service_with_a_due_lease(SETTLED_DRAIN_LEASE);
    let mut interest = svc
        .acquire(test_env_id(), test_resource_name(), 4, 0, None)
        .await;
    let QuotaAllocation::Granted(grant) = svc.reserve_grant(interest.clone(), 1).await else {
        panic!("the grant fits the lease of 4");
    };

    svc.renew_all().await;
    assert!(
        mock.renewed().is_empty(),
        "the renewal waits for the unaccepted grant"
    );
    // The inline wait threshold is zero, so a capacity wait would be refused at once.
    let mut fitting = Box::pin(svc.reserve_grant(interest.clone(), 1));
    assert!(
        futures::poll!(&mut fitting).is_pending(),
        "a lease that waits for its renewal admits no new grant, though 3 units are left, \
         and a reserve that fits waits for the renewal instead of its capacity deadline"
    );

    grant.accept(&mut interest);
    tokio::time::timeout(Duration::from_secs(2), renewed.notified())
        .await
        .expect("the lease renews when its last grant settles, without another pass");
    assert_eq!(mock.renewed()[0].unused, 3);
    let QuotaAllocation::Granted(served) = tokio::time::timeout(Duration::from_secs(2), fitting)
        .await
        .expect("the renewed lease serves the waiting reserve")
    else {
        panic!("a reserve that fits the renewed lease is granted");
    };
    assert_matches!(
        served.accept(&mut interest),
        Reservation::Bounded {
            epoch: LeaseEpoch(2),
            reserved: 1,
            ..
        }
    );
}

#[test]
async fn a_refund_prepared_while_a_renewal_drains_does_not_extend_the_drain() {
    let (mock, svc, renewed) = service_with_a_due_lease(SETTLED_DRAIN_LEASE);
    let mut interest = svc
        .acquire(test_env_id(), test_resource_name(), 4, 0, None)
        .await;
    interest.credit_rate = 0.0;
    let ReserveResult::Ok(first) = svc.try_reserve(&mut interest, 1).await else {
        panic!("the first reservation fits the lease of 4");
    };
    let ReserveResult::Ok(second) = svc.try_reserve(&mut interest, 1).await else {
        panic!("the second reservation fits the lease of 4");
    };
    let first = svc.prepare_commit(interest.clone(), first, 0).await;

    // The drain starts while the first refund persists and waits only for it.
    svc.renew_all().await;
    let second = svc.prepare_commit(interest, second, 0).await;
    assert!(
        mock.renewed().is_empty(),
        "the renewal waits for the refund prepared before it started"
    );

    first.publish();
    tokio::time::timeout(Duration::from_secs(2), renewed.notified())
        .await
        .expect("the lease renews when the refund prepared before the drain publishes");
    let renewals = mock.renewed();
    assert_eq!(
        (renewals.len(), renewals[0].epoch, renewals[0].unused),
        (1, 1, 3),
        "the renewal reports the 2 unreserved units and the first refund; the second refund, \
         prepared after the drain started, is still pending and counts as spent"
    );
    second.publish();
    assert_eq!(
        mock.renewed().len(),
        1,
        "a refund that publishes after the renewal does not renew the lease again"
    );
}

#[test]
async fn a_renewal_drain_ends_halfway_to_expiry_and_serves_other_reserves() {
    let (mock, svc, renewed) = service_with_a_due_lease(UNSETTLED_DRAIN_LEASE);
    let environment_id = test_env_id();
    let mut interest = svc
        .acquire(environment_id, test_resource_name(), 4, 0, None)
        .await;
    interest.credit_rate = 0.0;
    let ReserveResult::Ok(reservation) = svc.try_reserve(&mut interest, 2).await else {
        panic!("the reservation fits the lease of 4");
    };
    // The commit's End never persists in this test, so its refund stays unpublished.
    let unpublished = svc.prepare_commit(interest, reservation, 0).await;
    let other = svc
        .acquire(environment_id, test_resource_name(), 4, 0, None)
        .await;

    svc.renew_all().await;
    let mut waiting = Box::pin(svc.reserve_grant(other.clone(), 1));
    assert!(
        futures::poll!(&mut waiting).is_pending(),
        "the draining lease admits no new grant"
    );
    tokio::time::timeout(UNSETTLED_DRAIN_LEASE, renewed.notified())
        .await
        .expect("the drain ends before the lease expires although the refund never publishes");
    let QuotaAllocation::Granted(served) = tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .expect("a reserve of another caller does not wait for the unpublished refund")
    else {
        panic!("the renewed lease grants the reserve");
    };
    let mut other = other;
    assert_matches!(
        served.accept(&mut other),
        Reservation::Bounded {
            epoch: LeaseEpoch(2),
            ..
        }
    );
    assert_eq!(
        mock.renewed()[0].unused,
        2,
        "the renewal reports the unreserved units and counts the unpublished refund as spent"
    );
    drop(unpublished);
}
