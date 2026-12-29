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

use super::quota_lease::QuotaLease;
use super::quota_repo::{
    QuotaLeaseRecord, QuotaRepo, QuotaRepoError, QuotaResourceRecord, StoredQuotaResource,
    StoredQuotaState,
};
use super::quota_service::{QuotaError, QuotaService};
use super::quota_state::{MAX_RECLAIMED_PER_WRITE, PodLease, QuotaState};
use super::resource_definition_fetcher::{FetchError, ResourceDefinitionFetcher};
use crate::config::QuotaServiceConfig;
use crate::sharding::persistence::ExternalRevision;
use async_trait::async_trait;
use golem_common::model::Pod;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::quota::LeaseEpoch;
use golem_common::model::quota::{
    EnforcementAction, ResourceCapacityLimit, ResourceConcurrencyLimit, ResourceDefinition,
    ResourceDefinitionId, ResourceDefinitionRevision, ResourceLimit, ResourceName,
    ResourceRateLimit, TimePeriod,
};
use golem_service_base::repo::Blob;
use jiff::Timestamp;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;
use test_r::test;
use tokio::sync::RwLock;

/// A [`QuotaRepo`] that persists nothing, so these tests exercise the service and state
/// machinery without a database. Every write succeeds and reports the next revision, as a store
/// that accepted it would.
#[derive(Debug, Default)]
struct InMemoryQuotaRepo;

#[async_trait]
impl QuotaRepo for InMemoryQuotaRepo {
    async fn save_lease_change(
        &self,
        _resource: &QuotaResourceRecord,
        previous_revision: ExternalRevision,
        _lease: &QuotaLeaseRecord,
        _expired_pods: &[(Blob<IpAddr>, i32)],
    ) -> Result<ExternalRevision, QuotaRepoError> {
        Ok(previous_revision + 1)
    }

    async fn save_lease_release(
        &self,
        _resource: &QuotaResourceRecord,
        previous_revision: ExternalRevision,
        _pod_ip: Blob<IpAddr>,
        _pod_port: i32,
    ) -> Result<ExternalRevision, QuotaRepoError> {
        Ok(previous_revision + 1)
    }

    async fn save_resource(
        &self,
        _record: &QuotaResourceRecord,
        previous_revision: ExternalRevision,
    ) -> Result<ExternalRevision, QuotaRepoError> {
        Ok(previous_revision + 1)
    }

    async fn delete_resource_and_leases(
        &self,
        _resource_definition_id: ResourceDefinitionId,
    ) -> Result<(), QuotaRepoError> {
        Ok(())
    }

    async fn get_all(&self) -> Result<StoredQuotaState, QuotaRepoError> {
        Ok(StoredQuotaState::default())
    }

    async fn get_resource(
        &self,
        _resource_definition_id: ResourceDefinitionId,
    ) -> Result<Option<(StoredQuotaResource, Vec<QuotaLeaseRecord>)>, QuotaRepoError> {
        Ok(None)
    }

    async fn delete_leases_for_resource(
        &self,
        _resource_definition_id: ResourceDefinitionId,
    ) -> Result<(), QuotaRepoError> {
        Ok(())
    }
}

fn test_repo() -> Arc<dyn QuotaRepo> {
    Arc::new(InMemoryQuotaRepo)
}

fn test_config() -> QuotaServiceConfig {
    QuotaServiceConfig {
        lease_duration: Duration::from_secs(60),
        definition_staleness_ttl: Duration::from_secs(300),
        min_executors: 2,
    }
}

fn make_definition(env_id: EnvironmentId, name: &str) -> ResourceDefinition {
    ResourceDefinition {
        id: ResourceDefinitionId(uuid::Uuid::new_v4()),
        revision: ResourceDefinitionRevision::INITIAL,
        environment_id: env_id,
        name: ResourceName(name.to_string()),
        limit: ResourceLimit::Capacity(ResourceCapacityLimit { value: 100 }),
        enforcement_action: EnforcementAction::Reject,
        unit: "token".to_string(),
        units: "tokens".to_string(),
    }
}

fn make_definition_with_id(
    id: ResourceDefinitionId,
    env_id: EnvironmentId,
    name: &str,
    revision: ResourceDefinitionRevision,
) -> ResourceDefinition {
    ResourceDefinition {
        id,
        revision,
        environment_id: env_id,
        name: ResourceName(name.to_string()),
        limit: ResourceLimit::Capacity(ResourceCapacityLimit { value: 100 }),
        enforcement_action: EnforcementAction::Reject,
        unit: "token".to_string(),
        units: "tokens".to_string(),
    }
}

struct InMemoryFetcher {
    definitions: RwLock<HashMap<(EnvironmentId, ResourceName), ResourceDefinition>>,
}

impl InMemoryFetcher {
    fn new() -> Self {
        Self {
            definitions: RwLock::new(HashMap::new()),
        }
    }

    async fn put(&self, def: ResourceDefinition) {
        let key = (def.environment_id, def.name.clone());
        self.definitions.write().await.insert(key, def);
    }

    async fn remove(&self, env_id: EnvironmentId, name: &str) {
        self.definitions
            .write()
            .await
            .remove(&(env_id, ResourceName(name.to_string())));
    }
}

#[async_trait]
impl ResourceDefinitionFetcher for InMemoryFetcher {
    async fn fetch_by_id(
        &self,
        id: ResourceDefinitionId,
    ) -> Result<ResourceDefinition, FetchError> {
        self.definitions
            .read()
            .await
            .values()
            .find(|def| def.id == id)
            .cloned()
            .ok_or(FetchError::NotFound)
    }

    async fn resolve_by_name(
        &self,
        environment_id: EnvironmentId,
        name: ResourceName,
    ) -> Result<ResourceDefinition, FetchError> {
        self.definitions
            .read()
            .await
            .get(&(environment_id, name))
            .cloned()
            .ok_or(FetchError::NotFound)
    }

    async fn invalidate(&self, _environment_id: EnvironmentId, _name: ResourceName) {}

    async fn invalidate_all(&self) {}
}

fn assert_unlimited(lease: &QuotaLease) {
    assert!(
        matches!(lease, QuotaLease::Unlimited { .. }),
        "expected Unlimited, got: {lease:?}"
    );
}

impl QuotaLease {
    fn epoch(&self) -> LeaseEpoch {
        match self {
            QuotaLease::Bounded { epoch, .. } => *epoch,
            QuotaLease::Unlimited { .. } => panic!("epoch() called on Unlimited lease"),
        }
    }

    fn id(&self) -> ResourceDefinitionId {
        match self {
            QuotaLease::Bounded {
                resource_definition_id,
                ..
            } => *resource_definition_id,
            QuotaLease::Unlimited { .. } => panic!("id() called on Unlimited lease"),
        }
    }

    fn allocated_amount(&self) -> u64 {
        match self {
            QuotaLease::Bounded {
                allocated_amount, ..
            } => *allocated_amount,
            QuotaLease::Unlimited { .. } => panic!("allocated_amount() called on Unlimited lease"),
        }
    }

    fn total_available_amount(&self) -> u64 {
        match self {
            QuotaLease::Bounded {
                total_available_amount,
                ..
            } => *total_available_amount,
            QuotaLease::Unlimited { .. } => {
                panic!("total_available_amount() called on Unlimited lease")
            }
        }
    }
}

fn env_id() -> EnvironmentId {
    EnvironmentId(uuid::Uuid::new_v4())
}

fn test_pod() -> Pod {
    Pod {
        ip: IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
        port: 9000,
    }
}

fn test_pod_2() -> Pod {
    Pod {
        ip: IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
        port: 9001,
    }
}

#[test]
async fn acquire_lease_returns_lease_for_existing_resource() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_definition(env, "tokens");
    fetcher.put(def.clone()).await;

    let svc = QuotaService::new(test_config(), fetcher, test_repo());
    let lease = svc
        .acquire_lease(env, ResourceName("tokens".into()), test_pod())
        .await
        .unwrap();

    assert_eq!(lease.id(), def.id);
    assert_eq!(lease.epoch(), LeaseEpoch::initial());
}

#[test]
async fn quota_lease_wire_replies_include_configured_ttl() {
    use golem_api_grpc::proto::golem::common::{QuotaLease as WireQuotaLease, quota_lease::Kind};

    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    fetcher.put(make_definition(env, "tokens")).await;
    let config = QuotaServiceConfig {
        lease_duration: Duration::new(17, 250_000_000),
        ..test_config()
    };
    let expected = Some(prost_types::Duration {
        seconds: 17,
        nanos: 250_000_000,
    });
    let svc = QuotaService::new(config, fetcher, test_repo());

    let bounded = svc
        .acquire_lease(env, ResourceName("tokens".into()), test_pod())
        .await
        .unwrap();
    let bounded_record = (bounded.id(), bounded.epoch());
    let unlimited = svc
        .acquire_lease(env, ResourceName("unmetered".into()), test_pod())
        .await
        .unwrap();

    let Some(Kind::Bounded(bounded)) = WireQuotaLease::from(bounded).kind else {
        panic!("expected a bounded wire reply");
    };
    let Some(Kind::Unlimited(unlimited)) = WireQuotaLease::from(unlimited).kind else {
        panic!("expected an unlimited wire reply");
    };
    assert_eq!(bounded.lease_ttl, expected);
    assert_eq!(unlimited.lease_ttl, expected);

    let renewed = svc
        .renew_lease(
            bounded_record.0,
            test_pod(),
            bounded_record.1,
            bounded.allocation,
            Vec::new(),
        )
        .await
        .unwrap();
    let Some(Kind::Bounded(renewed)) = WireQuotaLease::from(renewed).kind else {
        panic!("expected a bounded wire renewal");
    };
    assert_eq!(renewed.lease_ttl, expected);
}

#[test]
async fn release_lease_fails_for_unknown_resource() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let svc = QuotaService::new(test_config(), fetcher, test_repo());

    let result = svc
        .release_lease(
            ResourceDefinitionId(uuid::Uuid::new_v4()),
            test_pod(),
            LeaseEpoch::initial(),
            0,
        )
        .await;
    assert!(matches!(result, Err(QuotaError::LeaseNotFound { .. })));
}

#[test]
async fn acquire_lease_increments_epoch_on_repeated_calls() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_definition(env, "tokens");
    fetcher.put(def).await;

    let svc = QuotaService::new(test_config(), fetcher, test_repo());
    let pod = test_pod();

    let l1 = svc
        .acquire_lease(env, ResourceName("tokens".into()), pod)
        .await
        .unwrap();
    let l2 = svc
        .acquire_lease(env, ResourceName("tokens".into()), pod)
        .await
        .unwrap();

    assert_eq!(l1.epoch(), LeaseEpoch::initial());
    assert_eq!(l2.epoch(), LeaseEpoch::initial().next());
}

#[test]
async fn acquire_lease_tracks_separate_epochs_per_pod() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_definition(env, "tokens");
    fetcher.put(def).await;

    let svc = QuotaService::new(test_config(), fetcher, test_repo());

    let l1 = svc
        .acquire_lease(env, ResourceName("tokens".into()), test_pod())
        .await
        .unwrap();
    let l2 = svc
        .acquire_lease(env, ResourceName("tokens".into()), test_pod_2())
        .await
        .unwrap();

    // Both pods get initial epoch independently.
    assert_eq!(l1.epoch(), LeaseEpoch::initial());
    assert_eq!(l2.epoch(), LeaseEpoch::initial());
}

#[test]
async fn renew_lease_succeeds_with_correct_epoch() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_definition(env, "tokens");
    let id = def.id;
    fetcher.put(def).await;

    let svc = QuotaService::new(test_config(), fetcher, test_repo());
    let pod = test_pod();

    let l1 = svc
        .acquire_lease(env, ResourceName("tokens".into()), pod)
        .await
        .unwrap();

    let l2 = svc
        .renew_lease(id, pod, l1.epoch(), 0, vec![])
        .await
        .unwrap();

    assert_eq!(l2.id(), id);
    assert_eq!(l2.epoch(), l1.epoch().next());
}

#[test]
async fn renew_lease_rejects_stale_epoch() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_definition(env, "tokens");
    let id = def.id;
    fetcher.put(def).await;

    let svc = QuotaService::new(test_config(), fetcher, test_repo());
    let pod = test_pod();

    let l1 = svc
        .acquire_lease(env, ResourceName("tokens".into()), pod)
        .await
        .unwrap();
    let l2 = svc
        .renew_lease(id, pod, l1.epoch(), 0, vec![])
        .await
        .unwrap();

    let result = svc.renew_lease(id, pod, l1.epoch(), 0, vec![]).await;
    assert!(matches!(result, Err(QuotaError::StaleEpoch { .. })));

    let l3 = svc
        .renew_lease(id, pod, l2.epoch(), 0, vec![])
        .await
        .unwrap();
    assert_eq!(l3.epoch(), l2.epoch().next());
}

#[test]
// `epoch` is a client-supplied argument straight off the wire (`grpc.rs` builds it as
// `LeaseEpoch(request.epoch)` with no validation), and `LeaseEpoch::next()` panics on overflow.
// A `u64::MAX` claim must be rejected as an ordinary stale epoch rather than aborting the
// process.
async fn renew_lease_rejects_u64_max_epoch_instead_of_panicking() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_definition(env, "tokens");
    let id = def.id;
    fetcher.put(def).await;

    let svc = QuotaService::new(test_config(), fetcher, test_repo());
    let pod = test_pod();

    svc.acquire_lease(env, ResourceName("tokens".into()), pod)
        .await
        .unwrap();

    let result = svc
        .renew_lease(id, pod, LeaseEpoch(u64::MAX), 0, vec![])
        .await;
    assert!(matches!(result, Err(QuotaError::StaleEpoch { .. })));
}

#[test]
async fn renew_lease_fails_for_unknown_pod() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_definition(env, "tokens");
    let id = def.id;
    fetcher.put(def).await;

    let svc = QuotaService::new(test_config(), fetcher, test_repo());
    let _ = svc
        .acquire_lease(env, ResourceName("tokens".into()), test_pod())
        .await
        .unwrap();

    let result = svc
        .renew_lease(id, test_pod_2(), LeaseEpoch::initial(), 0, vec![])
        .await;
    assert!(matches!(result, Err(QuotaError::LeaseNotFound { .. })));
}

#[test]
async fn acquire_lease_returns_unlimited_for_missing_resource() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let svc = QuotaService::new(test_config(), fetcher, test_repo());

    let lease = svc
        .acquire_lease(env_id(), ResourceName("missing".into()), test_pod())
        .await
        .unwrap();
    assert_unlimited(&lease);
}

#[test]
async fn renew_lease_fails_for_unknown_resource() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let svc = QuotaService::new(test_config(), fetcher, test_repo());

    let result = svc
        .renew_lease(
            ResourceDefinitionId(uuid::Uuid::new_v4()),
            test_pod(),
            LeaseEpoch::initial(),
            0,
            vec![],
        )
        .await;
    assert!(matches!(result, Err(QuotaError::LeaseNotFound { .. })));
}

#[test]
async fn renew_lease_fails_for_deleted_resource() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_definition(env, "tokens");
    let id = def.id;
    fetcher.put(def).await;

    let svc = QuotaService::new(test_config(), fetcher.clone(), test_repo());
    let pod = test_pod();

    let l1 = svc
        .acquire_lease(env, ResourceName("tokens".into()), pod)
        .await
        .unwrap();

    // Delete via CDC.
    fetcher.remove(env, "tokens").await;
    svc.on_resource_definition_changed(id).await;

    let result = svc.renew_lease(id, pod, l1.epoch(), 0, vec![]).await;
    assert!(matches!(result, Err(QuotaError::LeaseNotFound { .. })));
}

#[test]
async fn cdc_removes_deleted_resource() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_definition(env, "tokens");
    let id = def.id;
    fetcher.put(def).await;

    let svc = QuotaService::new(test_config(), fetcher.clone(), test_repo());
    let _ = svc
        .acquire_lease(env, ResourceName("tokens".into()), test_pod())
        .await
        .unwrap();

    fetcher.remove(env, "tokens").await;
    svc.on_resource_definition_changed(id).await;

    // Acquiring with the same name re-fetches — returns unlimited.
    let lease = svc
        .acquire_lease(env, ResourceName("tokens".into()), test_pod())
        .await
        .unwrap();
    assert_unlimited(&lease);
}

#[test]
async fn cdc_for_deleted_id_is_noop() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_definition(env, "tokens");
    let id = def.id;
    fetcher.put(def).await;

    let svc = QuotaService::new(test_config(), fetcher.clone(), test_repo());
    let _ = svc
        .acquire_lease(env, ResourceName("tokens".into()), test_pod())
        .await
        .unwrap();

    fetcher.remove(env, "tokens").await;
    svc.on_resource_definition_changed(id).await;

    // Repeated CDC for same deleted id is a no-op.
    svc.on_resource_definition_changed(id).await;
}

#[test]
async fn release_lease_succeeds_with_correct_epoch() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_definition(env, "tokens");
    let id = def.id;
    fetcher.put(def).await;

    let svc = QuotaService::new(test_config(), fetcher, test_repo());
    let pod = test_pod();

    let l1 = svc
        .acquire_lease(env, ResourceName("tokens".into()), pod)
        .await
        .unwrap();

    svc.release_lease(id, pod, l1.epoch(), 0).await.unwrap();
}

#[test]
async fn release_lease_removes_pod_from_leases() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_definition(env, "tokens");
    let id = def.id;
    fetcher.put(def).await;

    let svc = QuotaService::new(test_config(), fetcher, test_repo());
    let pod = test_pod();

    let l1 = svc
        .acquire_lease(env, ResourceName("tokens".into()), pod)
        .await
        .unwrap();

    svc.release_lease(id, pod, l1.epoch(), 0).await.unwrap();

    let result = svc.renew_lease(id, pod, l1.epoch(), 0, vec![]).await;
    assert!(matches!(result, Err(QuotaError::LeaseNotFound { .. })));
}

#[test]
async fn release_lease_rejects_stale_epoch() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_definition(env, "tokens");
    let id = def.id;
    fetcher.put(def).await;

    let svc = QuotaService::new(test_config(), fetcher, test_repo());
    let pod = test_pod();

    let l1 = svc
        .acquire_lease(env, ResourceName("tokens".into()), pod)
        .await
        .unwrap();
    let l2 = svc
        .renew_lease(id, pod, l1.epoch(), 0, vec![])
        .await
        .unwrap();

    let result = svc.release_lease(id, pod, l1.epoch(), 0).await;
    assert!(matches!(result, Err(QuotaError::StaleEpoch { .. })));

    svc.release_lease(id, pod, l2.epoch(), 0).await.unwrap();
}

#[test]
// Same defect class as `renew_lease_rejects_u64_max_epoch_instead_of_panicking`, on the release
// path's own `epoch.next()` comparison.
async fn release_lease_rejects_u64_max_epoch_instead_of_panicking() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_definition(env, "tokens");
    let id = def.id;
    fetcher.put(def).await;

    let svc = QuotaService::new(test_config(), fetcher, test_repo());
    let pod = test_pod();

    svc.acquire_lease(env, ResourceName("tokens".into()), pod)
        .await
        .unwrap();

    let result = svc.release_lease(id, pod, LeaseEpoch(u64::MAX), 0).await;
    assert!(matches!(result, Err(QuotaError::StaleEpoch { .. })));
}

#[test]
async fn release_lease_allows_re_acquire() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_definition(env, "tokens");
    let id = def.id;
    fetcher.put(def).await;

    let svc = QuotaService::new(test_config(), fetcher, test_repo());
    let pod = test_pod();

    let l1 = svc
        .acquire_lease(env, ResourceName("tokens".into()), pod)
        .await
        .unwrap();

    svc.release_lease(id, pod, l1.epoch(), 0).await.unwrap();

    let l2 = svc
        .acquire_lease(env, ResourceName("tokens".into()), pod)
        .await
        .unwrap();
    assert_eq!(l2.epoch(), LeaseEpoch::initial());
}

#[test]
async fn cdc_refreshes_definition_in_live_entry() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let id = ResourceDefinitionId(uuid::Uuid::new_v4());
    let rev0 = ResourceDefinitionRevision::INITIAL;
    let rev1 = rev0.next().unwrap();
    let v1 = make_definition_with_id(id, env, "tokens", rev0);
    fetcher.put(v1).await;

    let svc = QuotaService::new(test_config(), fetcher.clone(), test_repo());
    let l1 = svc
        .acquire_lease(env, ResourceName("tokens".into()), test_pod())
        .await
        .unwrap();

    let v2 = make_definition_with_id(id, env, "tokens", rev1);
    fetcher.put(v2).await;

    svc.on_resource_definition_changed(id).await;

    let l2 = svc
        .acquire_lease(env, ResourceName("tokens".into()), test_pod())
        .await
        .unwrap();

    assert_eq!(l2.id(), id);
    assert!(l2.epoch() > l1.epoch());
}

#[test]
async fn registry_reload_refreshes_live_entries() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let id = ResourceDefinitionId(uuid::Uuid::new_v4());
    let rev0 = ResourceDefinitionRevision::INITIAL;
    let rev1 = rev0.next().unwrap();
    let v1 = make_definition_with_id(id, env, "tokens", rev0);
    fetcher.put(v1).await;

    let svc = QuotaService::new(test_config(), fetcher.clone(), test_repo());
    let _ = svc
        .acquire_lease(env, ResourceName("tokens".into()), test_pod())
        .await
        .unwrap();

    let v2 = make_definition_with_id(id, env, "tokens", rev1);
    fetcher.put(v2).await;

    svc.on_registry_reload().await;

    // Lease should reflect updated definition after refresh.
    let lease = svc
        .acquire_lease(env, ResourceName("tokens".into()), test_pod())
        .await
        .unwrap();
    assert_eq!(lease.id(), id);
}

#[test]
async fn registry_reload_clears_definition_cache() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let svc = QuotaService::new(test_config(), fetcher.clone(), test_repo());

    // First acquire: resource doesn't exist — gets unlimited.
    let r1 = svc
        .acquire_lease(env, ResourceName("missing".into()), test_pod())
        .await
        .unwrap();
    assert_unlimited(&r1);

    let def = make_definition(env, "missing");
    fetcher.put(def.clone()).await;

    svc.on_registry_reload().await;

    // Cache was cleared, so re-fetches successfully.
    let lease = svc
        .acquire_lease(env, ResourceName("missing".into()), test_pod())
        .await
        .unwrap();
    assert_eq!(lease.id(), def.id);
}

#[test]
async fn cdc_handles_name_replaced_with_new_id() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let id1 = ResourceDefinitionId(uuid::Uuid::new_v4());
    let rev0 = ResourceDefinitionRevision::INITIAL;
    let v1 = make_definition_with_id(id1, env, "tokens", rev0);
    fetcher.put(v1).await;

    let svc = QuotaService::new(test_config(), fetcher.clone(), test_repo());
    let _ = svc
        .acquire_lease(env, ResourceName("tokens".into()), test_pod())
        .await
        .unwrap();

    // Replace with a new id under the same name.
    let id2 = ResourceDefinitionId(uuid::Uuid::new_v4());
    let v2 = make_definition_with_id(id2, env, "tokens", rev0);
    fetcher.put(v2).await;

    // CDC for old id: removes id1.
    // In production, the registry_event_subscriber also invalidates the fetcher cache.
    fetcher.invalidate(env, ResourceName("tokens".into())).await;
    svc.on_resource_definition_changed(id1).await;

    // Next acquire resolves to new id.
    let lease = svc
        .acquire_lease(env, ResourceName("tokens".into()), test_pod())
        .await
        .unwrap();
    assert_eq!(lease.id(), id2);
    assert_eq!(lease.epoch(), LeaseEpoch::initial());
}

#[test]
async fn single_pod_gets_fair_share_not_full_budget() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_definition(env, "tokens");
    fetcher.put(def).await;

    // min_executors=2, so single pod gets 100/2 = 50.
    let svc = QuotaService::new(test_config(), fetcher, test_repo());
    let lease = svc
        .acquire_lease(env, ResourceName("tokens".into()), test_pod())
        .await
        .unwrap();

    assert_eq!(lease.allocated_amount(), 50);
}

#[test]
async fn two_pods_each_get_fair_share() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_definition(env, "tokens");
    fetcher.put(def).await;

    // min_executors=2.
    let svc = QuotaService::new(test_config(), fetcher, test_repo());

    let l1 = svc
        .acquire_lease(env, ResourceName("tokens".into()), test_pod())
        .await
        .unwrap();
    // First pod: 100 / max(1, 2) = 50.
    assert_eq!(l1.allocated_amount(), 50);

    let l2 = svc
        .acquire_lease(env, ResourceName("tokens".into()), test_pod_2())
        .await
        .unwrap();
    // Second pod: 50 remaining / max(2, 2) = 25.
    assert_eq!(l2.allocated_amount(), 25);
}

#[test]
async fn renew_returns_unused_and_reallocates() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_definition(env, "tokens");
    fetcher.put(def).await;

    let svc = QuotaService::new(test_config(), fetcher, test_repo());

    let l1 = svc
        .acquire_lease(env, ResourceName("tokens".into()), test_pod())
        .await
        .unwrap();
    // Gets 50 (100 / min_executors=2).
    assert_eq!(l1.allocated_amount(), 50);

    // Pod used 10, returning 40 unused.
    let l2 = svc
        .renew_lease(l1.id(), test_pod(), l1.epoch(), 40, vec![])
        .await
        .unwrap();

    // Remaining was 50, +40 returned = 90. Single pod: 90 / max(1,2) = 45.
    assert_eq!(l2.allocated_amount(), 45);
}

#[test]
async fn release_returns_unused_to_pool() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_definition(env, "tokens");
    let id = def.id;
    fetcher.put(def).await;

    let svc = QuotaService::new(test_config(), fetcher, test_repo());

    let l1 = svc
        .acquire_lease(env, ResourceName("tokens".into()), test_pod())
        .await
        .unwrap();
    assert_eq!(l1.allocated_amount(), 50);

    // Release with 30 unused.
    svc.release_lease(id, test_pod(), l1.epoch(), 30)
        .await
        .unwrap();

    // Remaining was 50 + 30 returned = 80. New pod: 80 / max(1, 2) = 40.
    let l2 = svc
        .acquire_lease(env, ResourceName("tokens".into()), test_pod_2())
        .await
        .unwrap();
    assert_eq!(l2.allocated_amount(), 40);
}

#[test]
async fn unused_capped_at_allocated() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_definition(env, "tokens");
    fetcher.put(def).await;

    let svc = QuotaService::new(test_config(), fetcher, test_repo());

    let l1 = svc
        .acquire_lease(env, ResourceName("tokens".into()), test_pod())
        .await
        .unwrap();
    assert_eq!(l1.allocated_amount(), 50);

    // Executor claims 200 unused — capped at allocated (50).
    // Remaining was 50, +50 returned = 100. 100 / max(1,2) = 50.
    let l2 = svc
        .renew_lease(l1.id(), test_pod(), l1.epoch(), 200, vec![])
        .await
        .unwrap();
    assert_eq!(l2.allocated_amount(), 50);
}

#[test]
async fn exhausted_when_no_remaining_budget() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_definition(env, "tokens");
    fetcher.put(def).await;

    // min_executors=1 so first pod takes everything.
    let config = QuotaServiceConfig {
        min_executors: 1,
        ..test_config()
    };
    let svc = QuotaService::new(config, fetcher, test_repo());

    let l1 = svc
        .acquire_lease(env, ResourceName("tokens".into()), test_pod())
        .await
        .unwrap();
    assert_eq!(l1.allocated_amount(), 100);

    let l2 = svc
        .acquire_lease(env, ResourceName("tokens".into()), test_pod_2())
        .await
        .unwrap();
    assert_eq!(l2.allocated_amount(), 0);
}

fn make_concurrency_definition(
    env_id: EnvironmentId,
    name: &str,
    value: u64,
) -> ResourceDefinition {
    ResourceDefinition {
        id: ResourceDefinitionId(uuid::Uuid::new_v4()),
        revision: ResourceDefinitionRevision::INITIAL,
        environment_id: env_id,
        name: ResourceName(name.to_string()),
        limit: ResourceLimit::Concurrency(ResourceConcurrencyLimit { value }),
        enforcement_action: EnforcementAction::Reject,
        unit: "slot".to_string(),
        units: "slots".to_string(),
    }
}

#[test]
async fn concurrency_expired_lease_returns_slots() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_concurrency_definition(env, "workers", 10);
    fetcher.put(def).await;

    let config = QuotaServiceConfig {
        lease_duration: Duration::from_millis(50),
        min_executors: 1,
        ..test_config()
    };
    let svc = QuotaService::new(config, fetcher, test_repo());
    let pod = test_pod();

    let l1 = svc
        .acquire_lease(env, ResourceName("workers".into()), pod)
        .await
        .unwrap();
    assert_eq!(l1.allocated_amount(), 10);

    tokio::time::sleep(Duration::from_millis(100)).await;

    // Expired concurrency lease returns all slots.
    let l2 = svc
        .acquire_lease(env, ResourceName("workers".into()), test_pod_2())
        .await
        .unwrap();
    assert_eq!(l2.allocated_amount(), 10);
}

#[test]
async fn concurrency_release_returns_all_slots() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_concurrency_definition(env, "workers", 10);
    let id = def.id;
    fetcher.put(def).await;

    let config = QuotaServiceConfig {
        min_executors: 1,
        ..test_config()
    };
    let svc = QuotaService::new(config, fetcher, test_repo());

    let l1 = svc
        .acquire_lease(env, ResourceName("workers".into()), test_pod())
        .await
        .unwrap();
    assert_eq!(l1.allocated_amount(), 10);

    // Release with unused=0 — but concurrency always returns all slots.
    svc.release_lease(id, test_pod(), l1.epoch(), 0)
        .await
        .unwrap();

    let l2 = svc
        .acquire_lease(env, ResourceName("workers".into()), test_pod_2())
        .await
        .unwrap();
    assert_eq!(l2.allocated_amount(), 10);
}

#[test]
async fn capacity_expired_lease_loses_budget() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_definition(env, "tokens");
    fetcher.put(def).await;

    let config = QuotaServiceConfig {
        lease_duration: Duration::from_millis(50),
        min_executors: 1,
        ..test_config()
    };
    let svc = QuotaService::new(config, fetcher, test_repo());

    let l1 = svc
        .acquire_lease(env, ResourceName("tokens".into()), test_pod())
        .await
        .unwrap();
    assert_eq!(l1.allocated_amount(), 100);

    tokio::time::sleep(Duration::from_millis(100)).await;

    // Expired capacity lease loses budget — assume executor consumed it all.
    let l2 = svc
        .acquire_lease(env, ResourceName("tokens".into()), test_pod_2())
        .await
        .unwrap();
    assert_eq!(l2.allocated_amount(), 0);
}

#[test]
async fn capacity_release_returns_only_reported_unused() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_definition(env, "tokens");
    let id = def.id;
    fetcher.put(def).await;

    let config = QuotaServiceConfig {
        min_executors: 1,
        ..test_config()
    };
    let svc = QuotaService::new(config, fetcher, test_repo());

    let l1 = svc
        .acquire_lease(env, ResourceName("tokens".into()), test_pod())
        .await
        .unwrap();
    assert_eq!(l1.allocated_amount(), 100);

    // Executor consumed 60, returning 40 unused.
    svc.release_lease(id, test_pod(), l1.epoch(), 40)
        .await
        .unwrap();

    let l2 = svc
        .acquire_lease(env, ResourceName("tokens".into()), test_pod_2())
        .await
        .unwrap();
    // Only the 40 unused was returned, not the full 100.
    assert_eq!(l2.allocated_amount(), 40);
}

fn make_rate_definition(
    env_id: EnvironmentId,
    name: &str,
    value: u64,
    period: TimePeriod,
    max: u64,
) -> ResourceDefinition {
    ResourceDefinition {
        id: ResourceDefinitionId(uuid::Uuid::new_v4()),
        revision: ResourceDefinitionRevision::INITIAL,
        environment_id: env_id,
        name: ResourceName(name.to_string()),
        limit: ResourceLimit::Rate(ResourceRateLimit { value, period, max }),
        enforcement_action: EnforcementAction::Throttle,
        unit: "request".to_string(),
        units: "requests".to_string(),
    }
}

#[test]
async fn rate_limit_allocates_from_pool() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_rate_definition(env, "api-calls", 100, TimePeriod::Second, 100);
    fetcher.put(def).await;

    let config = QuotaServiceConfig {
        min_executors: 1,
        ..test_config()
    };
    let svc = QuotaService::new(config, fetcher, test_repo());

    // Pool starts at max=100. Single executor gets 100.
    let lease = svc
        .acquire_lease(env, ResourceName("api-calls".into()), test_pod())
        .await
        .unwrap();
    assert_eq!(lease.allocated_amount(), 100);
}

#[test]
async fn rate_limit_divides_pool_across_executors() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_rate_definition(env, "api-calls", 100, TimePeriod::Minute, 100);
    fetcher.put(def).await;

    // min_executors=2, so single pod gets half the pool (100/2 = 50).
    let svc = QuotaService::new(test_config(), fetcher, test_repo());

    let l1 = svc
        .acquire_lease(env, ResourceName("api-calls".into()), test_pod())
        .await
        .unwrap();
    assert_eq!(l1.allocated_amount(), 50);

    let l2 = svc
        .acquire_lease(env, ResourceName("api-calls".into()), test_pod_2())
        .await
        .unwrap();
    // Remaining 50 / max(2, 2) = 25.
    assert_eq!(l2.allocated_amount(), 25);
}

#[test]
async fn rate_limit_renew_returns_unused_to_pool() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_rate_definition(env, "api-calls", 90, TimePeriod::Second, 90);
    fetcher.put(def).await;

    let config = QuotaServiceConfig {
        min_executors: 1,
        ..test_config()
    };
    let svc = QuotaService::new(config, fetcher, test_repo());

    // Pod 1 acquires — gets full pool (90).
    let l1 = svc
        .acquire_lease(env, ResourceName("api-calls".into()), test_pod())
        .await
        .unwrap();
    assert_eq!(l1.allocated_amount(), 90);

    // Pod 2 acquires — pool is 0, gets Exhausted.
    let l2 = svc
        .acquire_lease(env, ResourceName("api-calls".into()), test_pod_2())
        .await
        .unwrap();
    assert_eq!(l2.allocated_amount(), 0);

    // Pod 1 renews returning 45 unused. Pool refills from rate + returned.
    // 45 returned, remaining = 45, divided by 2 active = 22.
    let l1_renewed = svc
        .renew_lease(l1.id(), test_pod(), l1.epoch(), 45, vec![])
        .await
        .unwrap();
    assert_eq!(l1_renewed.allocated_amount(), 22);
}

#[test]
async fn rate_limit_refills_after_full_period() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    // 100/second with max=100.
    let def = make_rate_definition(env, "api-calls", 100, TimePeriod::Second, 100);
    fetcher.put(def).await;

    let config = QuotaServiceConfig {
        min_executors: 1,
        ..test_config()
    };
    let svc = QuotaService::new(config, fetcher, test_repo());

    let l1 = svc
        .acquire_lease(env, ResourceName("api-calls".into()), test_pod())
        .await
        .unwrap();
    assert_eq!(l1.allocated_amount(), 100);

    // Consume all tokens, wait less than a full period — no refill.
    tokio::time::sleep(Duration::from_millis(500)).await;

    let l2 = svc
        .renew_lease(l1.id(), test_pod(), l1.epoch(), 0, vec![])
        .await
        .unwrap();
    assert_eq!(l2.allocated_amount(), 0);

    // Wait for a full period to elapse from the start.
    tokio::time::sleep(Duration::from_millis(600)).await;

    let l3 = svc
        .renew_lease(l1.id(), test_pod(), l2.epoch(), 0, vec![])
        .await
        .unwrap();
    assert_eq!(l3.allocated_amount(), 100);
}

#[test]
async fn rate_limit_no_partial_refill() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    // 1000/second with max=1000.
    let def = make_rate_definition(env, "api-calls", 1000, TimePeriod::Second, 1000);
    fetcher.put(def).await;

    let config = QuotaServiceConfig {
        min_executors: 1,
        ..test_config()
    };
    let svc = QuotaService::new(config, fetcher, test_repo());

    let l1 = svc
        .acquire_lease(env, ResourceName("api-calls".into()), test_pod())
        .await
        .unwrap();
    assert_eq!(l1.allocated_amount(), 1000);

    // Wait 500ms — less than 1 full period. Should get nothing.
    tokio::time::sleep(Duration::from_millis(500)).await;

    let l2 = svc
        .renew_lease(l1.id(), test_pod(), l1.epoch(), 0, vec![])
        .await
        .unwrap();
    assert_eq!(l2.allocated_amount(), 0);
}

#[test]
async fn capacity_limit_does_not_refill() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let def = make_definition(env, "tokens");
    fetcher.put(def).await;

    let config = QuotaServiceConfig {
        min_executors: 1,
        ..test_config()
    };
    let svc = QuotaService::new(config, fetcher, test_repo());
    let pod = test_pod();

    let l1 = svc
        .acquire_lease(env, ResourceName("tokens".into()), pod)
        .await
        .unwrap();
    assert_eq!(l1.allocated_amount(), 100);

    // Wait and renew with 0 unused — capacity does not refill.
    tokio::time::sleep(Duration::from_millis(100)).await;

    let l2 = svc
        .renew_lease(l1.id(), pod, l1.epoch(), 0, vec![])
        .await
        .unwrap();
    assert_eq!(l2.allocated_amount(), 0);
}

/// Stores `limit` as the next revision of `definition` and lets the service pick it up.
async fn update_limit(
    svc: &QuotaService,
    fetcher: &InMemoryFetcher,
    definition: &mut ResourceDefinition,
    limit: ResourceLimit,
) {
    definition.revision = definition.revision.next().unwrap();
    definition.limit = limit;
    fetcher.put(definition.clone()).await;
    svc.on_resource_definition_changed(definition.id).await;
}

fn rate(value: u64, max: u64) -> ResourceLimit {
    ResourceLimit::Rate(ResourceRateLimit {
        value,
        period: TimePeriod::Hour,
        max,
    })
}

#[test]
async fn periodic_refresh_of_unchanged_definition_keeps_spent_budget() {
    for definition in [
        make_rate_definition(env_id(), "api-calls", 100, TimePeriod::Hour, 100),
        make_definition(env_id(), "tokens"),
    ] {
        let fetcher = Arc::new(InMemoryFetcher::new());
        fetcher.put(definition.clone()).await;
        let config = QuotaServiceConfig {
            definition_staleness_ttl: Duration::ZERO,
            min_executors: 1,
            ..test_config()
        };
        let svc = QuotaService::new(config, fetcher, test_repo());
        let pod = test_pod();

        let l1 = svc
            .acquire_lease(definition.environment_id, definition.name.clone(), pod)
            .await
            .unwrap();
        assert_eq!(l1.allocated_amount(), 100);

        // Every call refreshes the definition, and each renewal reports the grant as spent.
        let l2 = svc
            .renew_lease(definition.id, pod, l1.epoch(), 0, vec![])
            .await
            .unwrap();
        let l3 = svc
            .renew_lease(definition.id, pod, l2.epoch(), 0, vec![])
            .await
            .unwrap();
        assert_eq!(
            (l2.allocated_amount(), l3.allocated_amount()),
            (0, 0),
            "refreshing {:?} refilled the spent budget",
            definition.limit
        );
    }
}

#[test]
async fn rate_max_shrink_keeps_spent_budget_and_clamps_to_new_max() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let mut def = make_rate_definition(env, "api-calls", 10, TimePeriod::Hour, 100);
    fetcher.put(def.clone()).await;
    let config = QuotaServiceConfig {
        min_executors: 1,
        ..test_config()
    };
    let svc = QuotaService::new(config, fetcher.clone(), test_repo());

    let l1 = svc
        .acquire_lease(env, def.name.clone(), test_pod())
        .await
        .unwrap();
    assert_eq!(l1.allocated_amount(), 100);
    // 30 spent, 70 left in the pool.
    svc.release_lease(def.id, test_pod(), l1.epoch(), 70)
        .await
        .unwrap();

    update_limit(&svc, &fetcher, &mut def, rate(10, 80)).await;
    let l2 = svc
        .acquire_lease(env, def.name.clone(), test_pod())
        .await
        .unwrap();
    assert_eq!(
        l2.allocated_amount(),
        70,
        "the spent part of the burst came back"
    );
    svc.release_lease(def.id, test_pod(), l2.epoch(), 70)
        .await
        .unwrap();

    update_limit(&svc, &fetcher, &mut def, rate(10, 50)).await;
    let l3 = svc
        .acquire_lease(env, def.name.clone(), test_pod())
        .await
        .unwrap();
    assert_eq!(
        l3.allocated_amount(),
        50,
        "the balance is above the new max"
    );
}

#[test]
async fn rate_max_shrink_clamps_unused_budget_returned_by_an_older_lease() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let mut def = make_rate_definition(env, "api-calls", 10, TimePeriod::Hour, 100);
    fetcher.put(def.clone()).await;
    let config = QuotaServiceConfig {
        min_executors: 1,
        ..test_config()
    };
    let svc = QuotaService::new(config, fetcher.clone(), test_repo());

    let l1 = svc
        .acquire_lease(env, def.name.clone(), test_pod())
        .await
        .unwrap();
    assert_eq!(l1.allocated_amount(), 100);

    update_limit(&svc, &fetcher, &mut def, rate(10, 20)).await;

    // The lease granted under the old max returns all of it unused.
    let l2 = svc
        .renew_lease(def.id, test_pod(), l1.epoch(), 100, vec![])
        .await
        .unwrap();
    assert_eq!(l2.allocated_amount(), 20);
}

#[test]
async fn rate_max_growth_grants_no_new_burst() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let mut def = make_rate_definition(env, "api-calls", 10, TimePeriod::Hour, 100);
    fetcher.put(def.clone()).await;
    let config = QuotaServiceConfig {
        min_executors: 1,
        ..test_config()
    };
    let svc = QuotaService::new(config, fetcher.clone(), test_repo());

    let l1 = svc
        .acquire_lease(env, def.name.clone(), test_pod())
        .await
        .unwrap();
    svc.release_lease(def.id, test_pod(), l1.epoch(), 70)
        .await
        .unwrap();

    update_limit(&svc, &fetcher, &mut def, rate(10, 1000)).await;
    let l2 = svc
        .acquire_lease(env, def.name.clone(), test_pod())
        .await
        .unwrap();
    assert_eq!(l2.allocated_amount(), 70);
}

#[test]
async fn capacity_change_keeps_consumed_amount() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let mut def = make_definition(env, "tokens");
    fetcher.put(def.clone()).await;
    let config = QuotaServiceConfig {
        min_executors: 1,
        ..test_config()
    };
    let svc = QuotaService::new(config, fetcher.clone(), test_repo());

    let l1 = svc
        .acquire_lease(env, def.name.clone(), test_pod())
        .await
        .unwrap();
    assert_eq!(l1.allocated_amount(), 100);
    // 60 consumed.
    svc.release_lease(def.id, test_pod(), l1.epoch(), 40)
        .await
        .unwrap();

    let mut acquire_after = async |value: u64| {
        update_limit(
            &svc,
            &fetcher,
            &mut def,
            ResourceLimit::Capacity(ResourceCapacityLimit { value }),
        )
        .await;
        let lease = svc
            .acquire_lease(env, def.name.clone(), test_pod())
            .await
            .unwrap();
        let allocated = lease.allocated_amount();
        svc.release_lease(def.id, test_pod(), lease.epoch(), allocated)
            .await
            .unwrap();
        allocated
    };

    assert_eq!(acquire_after(150).await, 90);
    assert_eq!(acquire_after(80).await, 20);
    assert_eq!(acquire_after(50).await, 0);
}

#[test]
async fn capacity_shrink_below_consumed_then_growth_keeps_the_debt() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let mut def = make_definition(env, "tokens");
    fetcher.put(def.clone()).await;
    let config = QuotaServiceConfig {
        min_executors: 1,
        ..test_config()
    };
    let svc = QuotaService::new(config, fetcher.clone(), test_repo());

    let l1 = svc
        .acquire_lease(env, def.name.clone(), test_pod())
        .await
        .unwrap();
    assert_eq!(l1.allocated_amount(), 100);
    // 60 consumed, 40 remaining.
    svc.release_lease(def.id, test_pod(), l1.epoch(), 40)
        .await
        .unwrap();

    // The limit drops below the consumed amount and comes back: 60 stays consumed.
    let capacity = |value| ResourceLimit::Capacity(ResourceCapacityLimit { value });
    update_limit(&svc, &fetcher, &mut def, capacity(50)).await;
    update_limit(&svc, &fetcher, &mut def, capacity(100)).await;

    let l2 = svc
        .acquire_lease(env, def.name.clone(), test_pod())
        .await
        .unwrap();
    assert_eq!(l2.allocated_amount(), 40);
}

#[test]
async fn concurrency_shrink_below_an_outstanding_lease_caps_its_return() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let mut def = make_concurrency_definition(env, "slots", 10);
    fetcher.put(def.clone()).await;
    let config = QuotaServiceConfig {
        min_executors: 1,
        ..test_config()
    };
    let svc = QuotaService::new(config, fetcher.clone(), test_repo());

    let l1 = svc
        .acquire_lease(env, def.name.clone(), test_pod())
        .await
        .unwrap();
    assert_eq!(l1.allocated_amount(), 10);

    // The limit shrinks to 5 while the lease holds all 10 slots, and the lease is released: the
    // pool is the new limit, not the old one.
    update_limit(
        &svc,
        &fetcher,
        &mut def,
        ResourceLimit::Concurrency(ResourceConcurrencyLimit { value: 5 }),
    )
    .await;
    svc.release_lease(def.id, test_pod(), l1.epoch(), 0)
        .await
        .unwrap();

    let l2 = svc
        .acquire_lease(env, def.name.clone(), test_pod())
        .await
        .unwrap();
    assert_eq!(l2.allocated_amount(), 5);
}

#[test]
async fn concurrency_reacquire_by_the_same_pod_counts_its_old_lease_once() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let mut def = make_concurrency_definition(env, "slots", 10);
    fetcher.put(def.clone()).await;
    let config = QuotaServiceConfig {
        min_executors: 1,
        ..test_config()
    };
    let svc = QuotaService::new(config, fetcher.clone(), test_repo());

    let l1 = svc
        .acquire_lease(env, def.name.clone(), test_pod())
        .await
        .unwrap();
    assert_eq!(l1.allocated_amount(), 10);
    assert_eq!(l1.total_available_amount(), 10);

    // Without a limit change, a second acquire by the same pod gets the same slots and total.
    let l2 = svc
        .acquire_lease(env, def.name.clone(), test_pod())
        .await
        .unwrap();
    assert_eq!(l2.allocated_amount(), 10);
    assert_eq!(l2.total_available_amount(), 10);

    // The limit shrinks to 5 while the lease holds all 10 slots. The second acquire replaces the
    // old lease, so its slots count once: the grant and the total are the new limit.
    update_limit(
        &svc,
        &fetcher,
        &mut def,
        ResourceLimit::Concurrency(ResourceConcurrencyLimit { value: 5 }),
    )
    .await;
    let l3 = svc
        .acquire_lease(env, def.name.clone(), test_pod())
        .await
        .unwrap();
    assert_eq!(l3.allocated_amount(), 5);
    assert_eq!(l3.total_available_amount(), 5);
}

#[test]
async fn capacity_shrink_below_an_outstanding_lease_caps_its_return() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let mut def = make_definition(env, "tokens");
    fetcher.put(def.clone()).await;
    let config = QuotaServiceConfig {
        min_executors: 1,
        ..test_config()
    };
    let svc = QuotaService::new(config, fetcher.clone(), test_repo());

    let l1 = svc
        .acquire_lease(env, def.name.clone(), test_pod())
        .await
        .unwrap();
    assert_eq!(l1.allocated_amount(), 100);

    // The limit shrinks to 50 while the lease holds all 100, and the lease returns all of it
    // unused: nothing is consumed, so the pool is the new limit, not the old one.
    update_limit(
        &svc,
        &fetcher,
        &mut def,
        ResourceLimit::Capacity(ResourceCapacityLimit { value: 50 }),
    )
    .await;
    svc.release_lease(def.id, test_pod(), l1.epoch(), 100)
        .await
        .unwrap();

    let l2 = svc
        .acquire_lease(env, def.name.clone(), test_pod())
        .await
        .unwrap();
    assert_eq!(l2.allocated_amount(), 50);
}

/// `count` one-slot leases on a 200-slot concurrency resource, all expired, the `i`-th expiring
/// `i` milliseconds after the first.
fn state_with_expired_leases(count: usize) -> QuotaState {
    let first_expiry = Timestamp::now() - jiff::SignedDuration::from_mins(5);
    let leases = (0..count)
        .map(|i| {
            let pod = Pod {
                ip: IpAddr::V4(Ipv4Addr::new(10, 0, (i / 256) as u8, (i % 256) as u8)),
                port: 9000,
            };
            let lease = PodLease {
                epoch: LeaseEpoch(1),
                allocated: 1,
                granted_at: first_expiry - jiff::SignedDuration::from_mins(1),
                expires_at: first_expiry + jiff::SignedDuration::from_millis(i as i64),
                pending_reservations: vec![],
            };
            (pod, lease)
        })
        .collect();
    QuotaState::from_persisted(
        make_concurrency_definition(env_id(), "slots", 200),
        200 - count as u64,
        0,
        Timestamp::now(),
        Timestamp::now(),
        leases,
    )
}

#[test]
// One lease change is one etcd transaction, which etcd caps at 128 operations. Reclaiming every
// expired lease at once would make the write for a mass expiry impossible to commit, and retrying
// it would build the same oversized transaction forever.
fn reclaim_is_capped_per_write_and_takes_the_earliest_expiries_first() {
    let mut state = state_with_expired_leases(130);
    let latest_ten: Vec<Pod> = {
        let mut by_expiry: Vec<_> = state.leases.iter().collect();
        by_expiry.sort_by_key(|(_, lease)| lease.expires_at);
        by_expiry[120..].iter().map(|(pod, _)| **pod).collect()
    };

    let first = state.reclaim_expired();
    assert_eq!(first.len(), MAX_RECLAIMED_PER_WRITE);
    assert_eq!(state.remaining, 70 + 120);
    let mut left: Vec<Pod> = state.leases.keys().copied().collect();
    left.sort();
    let mut expected = latest_ten.clone();
    expected.sort();
    assert_eq!(
        left, expected,
        "the latest expiries were not the ones left for later"
    );

    let second = state.reclaim_expired();
    assert_eq!(second.len(), 10);
    assert!(state.leases.is_empty());
    assert_eq!(state.remaining, 200, "a slot was lost or counted twice");
    assert!(state.reclaim_expired().is_empty());
}

#[test]
// `ensure_entry` keeps an existing entry, so an acquisition racing the removal of its resource can
// find the removal's tombstone still in place. That must fail the one request, not panic.
async fn acquiring_a_resource_that_is_being_removed_fails_without_panicking() {
    let fetcher = Arc::new(InMemoryFetcher::new());
    let env = env_id();
    let definition = make_definition(env, "being-removed");
    fetcher.put(definition.clone()).await;
    let svc = QuotaService::new(test_config(), fetcher, test_repo());

    svc.insert_tombstone(definition.id).await;

    let result = svc
        .acquire_lease(env, definition.name.clone(), test_pod())
        .await;
    assert!(
        matches!(result, Err(QuotaError::InternalError(_))),
        "expected the acquisition to fail cleanly, got {result:?}"
    );
}
