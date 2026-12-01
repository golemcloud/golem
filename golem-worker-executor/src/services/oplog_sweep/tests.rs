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

use golem_common::model::InvocationId;

use super::*;
use crate::model::ExecutionStatus;

use crate::services::oplog::OplogArchiveResult;
use crate::services::oplog::{
    BlobOplogArchiveService, CommitLevel, CompressedOplogArchiveService, EphemeralOplog,
    MultiLayerOplog, MultiLayerOplogService, OplogArchive, OplogError, OplogReadError,
    OplogService, PrimaryOplogService,
};
use crate::services::shard::ShardServiceDefault;
use crate::storage::indexed::memory::InMemoryIndexedStorage;
use crate::storage::indexed::{
    AgentIndexedState, AgentObservationSink, EpochClaimToken, IndexedStorageError,
    IndexedStorageNamespace, ReconciledEpochClaim, ReleaseAgentResult, UnsealAgentResult,
};
use async_trait::async_trait;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::agent::OwnerKind;
use golem_common::model::component::{ComponentId, ComponentRevision};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::OplogEntry;
use golem_common::model::{
    AgentFingerprint, AgentMetadata, AgentStatusRecord, RetryConfig, ShardEpoch,
    ShardLeaseRevision, Timestamp,
};
use golem_common::read_only_lock;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::storage::blob::memory::InMemoryBlobStorage;
use nonempty_collections::nev;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::num::NonZeroUsize;
use std::sync::RwLock;
use std::time::Duration;
use test_r::{test, timeout};
use uuid::Uuid;

const EPHEMERAL_L1: RouteId = RouteId { source_level: 1 };

#[test]
fn inspection_failure_backoff_grows_and_is_capped() {
    assert_eq!(inspection_backoff_passes(1), 1);
    assert_eq!(inspection_backoff_passes(2), 2);
    assert_eq!(inspection_backoff_passes(3), 4);
    assert_eq!(inspection_backoff_passes(32), 64);
}

/// The manager process behind every shard delivery in these tests.
const MANAGER: Uuid = Uuid::from_u128(0x5eed);

fn revision_of(incarnation: Uuid, number: u64) -> ShardLeaseRevision {
    ShardLeaseRevision {
        incarnation,
        number,
    }
}

fn agent(h: u128) -> AgentId {
    AgentId::from_parts(7, h)
}

fn component_id() -> ComponentId {
    ComponentId(Uuid::from_u128(0xc0))
}

fn create_entry(agent_id: &AgentId, environment_id: EnvironmentId) -> OplogEntry {
    OplogEntry::create(Box::new(golem_common::model::oplog::CreateParameters {
        standalone_tool: None,
        agent_id: *agent_id,
        component_id: component_id(),
        agent_type_name: None,
        canonical_key: None,
        constructor_parameters: None,
        owner_kind: OwnerKind::ComponentAgent,
        agent_mode: AgentMode::Ephemeral,
        component_revision: ComponentRevision::new(1).unwrap(),
        env: Vec::new(),
        environment_id,
        created_by: AccountId::new(),
        parent: None,
        component_size: 100,
        initial_total_linear_memory_size: 100,
        initial_active_plugins: HashSet::new(),
        local_agent_config: Vec::new(),
        instance_id: Uuid::new_v4(),
        create_request: golem_common::model::oplog::CreateRequest::new(
            golem_common::model::oplog::CreateRequestKind::GetOrCreate,
            None,
            golem_common::model::caller::Caller::anonymous(),
            &golem_common::model::invocation_context::InvocationContextStack::fresh_rounded(),
        ),
        never_live: false,
    }))
}

// --- pure functions -----------------------------------------------------------------------

#[test]
fn parse_agent_id_round_trips_the_layer_key() {
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &agent(1));
    assert_eq!(
        parse_agent_id(&owned_agent_id.storage_key()),
        Some(owned_agent_id)
    );
}

#[test]
fn parse_agent_id_rejects_malformed_keys() {
    assert_eq!(parse_agent_id("not-a-uuid/counter"), None);
    assert_eq!(parse_agent_id("no-separator"), None);
    assert_eq!(parse_agent_id(&format!("{}/", Uuid::new_v4())), None);
}

#[test]
fn owns_follows_the_shard_assignment() {
    let agent_id = agent(1);
    let shard_id = ShardId::from_routing_hash(ShardId::hash_agent_id(&agent_id), 4);

    let mine = ShardAssignment::unexpiring(4, [shard_id]);
    let theirs = ShardAssignment::unexpiring(4, []);

    assert!(owns(&mine, &agent_id));
    assert!(!owns(&theirs, &agent_id));
}

#[test]
fn an_agent_is_quiet_only_after_its_index_survives_a_pass() {
    let first = OplogIndex::from_u64(11);
    let second = OplogIndex::from_u64(12);
    let seen = |index, pass| Some(Seen { index, pass });

    assert_eq!(assess(None, first, 1), Verdict::Wait);
    assert_eq!(assess(seen(first, 0), second, 1), Verdict::Wait);
    assert_eq!(assess(seen(second, 0), second, 1), Verdict::Archive);
}

#[test]
fn a_sighting_from_the_same_pass_does_not_open_the_gate() {
    let index = OplogIndex::from_u64(11);

    assert_eq!(
        assess(Some(Seen { index, pass: 3 }), index, 3),
        Verdict::Wait,
        "a duplicate key within one pass is not a second sighting"
    );
    assert_eq!(
        assess(Some(Seen { index, pass: 2 }), index, 3),
        Verdict::Archive,
        "a sighting from the previous pass is"
    );
}

#[test]
fn a_tick_splits_its_budgets_across_its_routes() {
    let config = OplogSweepConfig {
        max_scanned_per_tick: 100,
        max_archives_per_tick: 10,
        ..OplogSweepConfig::default()
    };

    let mut budget = TickBudget::new(&config, 2);
    assert_eq!(
        budget.share(),
        Some(RouteShare {
            scans: 50,
            archives: 5
        }),
        "an even split, not the whole of it"
    );

    // A route that finds nothing leaves its share to the one behind it rather than wasting it.
    budget.spend(0, 0);
    assert_eq!(
        budget.share(),
        Some(RouteShare {
            scans: 100,
            archives: 10
        })
    );

    let mut budget = TickBudget::new(&config, 2);
    budget.spend(50, 5);
    assert_eq!(
        budget.share(),
        Some(RouteShare {
            scans: 50,
            archives: 5
        }),
        "and a route that spends its share does not"
    );
}

#[test]
fn a_spent_budget_hands_out_no_more_work() {
    let config = OplogSweepConfig {
        max_scanned_per_tick: 1,
        max_archives_per_tick: 1,
        ..OplogSweepConfig::default()
    };

    let mut budget = TickBudget::new(&config, 4);
    assert_eq!(
        budget.share(),
        Some(RouteShare {
            scans: 1,
            archives: 1
        }),
        "the first route gets the one key there is to spend"
    );
    budget.spend(1, 1);
    assert_eq!(
        budget.share(),
        None,
        "and there is nothing left for a second"
    );

    // Overshooting a share spends the budget too.
    let mut budget = TickBudget::new(&config, 4);
    budget.spend(10, 10);
    assert_eq!(budget.share(), None);

    // Either budget alone stops the tick.
    let mut budget = TickBudget::new(
        &OplogSweepConfig {
            max_scanned_per_tick: 100,
            max_archives_per_tick: 1,
            ..OplogSweepConfig::default()
        },
        4,
    );
    budget.spend(1, 1);
    assert_eq!(budget.share(), None);
}

#[test]
fn the_backoff_doubles_while_ticks_keep_running_past_their_deadline() {
    assert_eq!(next_backoff(1, true, 8), 2);
    assert_eq!(next_backoff(2, true, 8), 4);
    assert_eq!(next_backoff(4, true, 8), 8);
}

#[test]
fn the_backoff_stops_at_the_cap() {
    assert_eq!(
        next_backoff(8, true, 8),
        8,
        "doubling must not pass the cap"
    );
    assert_eq!(
        next_backoff(u32::MAX, true, 8),
        8,
        "and must not overflow on the way there"
    );
}

#[test]
fn one_tick_inside_its_deadline_returns_the_sweep_to_full_pace() {
    assert_eq!(next_backoff(8, false, 8), 1);
    assert_eq!(next_backoff(1, false, 8), 1);
}

#[test]
fn a_zero_cap_is_read_as_one_rather_than_disabling_the_wait() {
    assert_eq!(next_backoff(1, true, 0), 1);
    assert_eq!(next_backoff(4, true, 0), 1);
}

#[test]
fn a_route_names_its_mode_and_source_level() {
    assert_eq!(EPHEMERAL_L1.to_string(), "ephemeral-l1");
    assert_eq!(RouteId { source_level: 2 }.to_string(), "ephemeral-l2");
}

#[test]
fn only_ephemeral_layers_are_routed() {
    let layers = layers();
    let sweeper = build(
        &layers,
        OplogSweepConfig::default(),
        all_shards(),
        HashSet::new(),
    );

    assert!(
        sweeper.routes.iter().any(|route| route.id == EPHEMERAL_L1),
        "the ephemeral route is not optional"
    );
    let other: Vec<&IndexedStorageMetaNamespace> = sweeper
        .routes
        .iter()
        .map(|route| &route.namespace)
        .filter(|namespace| {
            !matches!(
                namespace,
                IndexedStorageMetaNamespace::CompressedOplog {
                    agent_mode: AgentMode::Ephemeral,
                    ..
                }
            )
        })
        .collect();
    assert!(
        other.is_empty(),
        "routed a namespace the archive step cannot survive: {other:?}"
    );
}

#[test]
fn tally_counts_every_outcome_once() {
    let report = tally([
        Outcome::Unparseable,
        Outcome::NotOwned,
        Outcome::Empty,
        Outcome::Waiting,
        Outcome::Resident,
        Outcome::Declined,
        Outcome::ArchiveFailed,
        Outcome::Archived,
        Outcome::Archived,
    ]);

    assert_eq!(report.count(Outcome::Archived), 2);
    assert_eq!(
        report.outcomes.iter().sum::<u64>(),
        9,
        "every outcome lands in exactly one counter"
    );
    assert_eq!(
        report.store_visits, 4,
        "and the ones that spent an archive attempt are counted again there"
    );
    assert_eq!(
        report.scanned, 0,
        "`tally` does not touch `scanned`: a walked key is charged once, by the route that \
             walked it, from the count the scan loop already keeps"
    );
}

#[test]
fn outcomes_are_counted_under_their_own_index() {
    for (index, outcome) in Outcome::ALL.into_iter().enumerate() {
        assert_eq!(outcome as usize, index, "{outcome:?}");
    }
}

#[test]
fn merge_adds_every_field() {
    // Distinct non-zero values, so a wrongly added field cannot match by coincidence.
    let left = RouteReport {
        scanned: 2,
        outcomes: [3, 4, 5, 6, 7, 8, 9, 10],
        store_visits: 12,
        truncated: false,
    };
    let right = RouteReport {
        scanned: 13,
        outcomes: [14, 15, 16, 17, 18, 19, 20, 21],
        store_visits: 23,
        truncated: true,
    };

    let merged = merge(left, right);
    assert_eq!(merged.scanned, 15);
    assert_eq!(merged.outcomes, [17, 19, 21, 23, 25, 27, 29, 31]);
    assert_eq!(merged.store_visits, 35);
    assert!(merged.truncated, "truncation is sticky");
}

#[test]
fn triage_settles_what_it_can_without_touching_storage() {
    let environment_id = EnvironmentId::new();
    let mine = agent(1);
    let my_shard = ShardId::from_routing_hash(ShardId::hash_agent_id(&mine), 4);
    // Found rather than guessed: with four shards a guessed ID often lands on the same shard.
    // The routing hash is the top 63 bits of the 90-bit H, so the candidates vary those bits.
    let theirs = (1u128..)
        .map(|i| agent(i << 27))
        .find(|candidate| {
            ShardId::from_routing_hash(ShardId::hash_agent_id(candidate), 4) != my_shard
        })
        .expect("no agent ID maps to another shard");
    let assignment = ShardAssignment::unexpiring(4, [my_shard]);

    let keys = vec![
        OwnedAgentId::new(environment_id, &mine).storage_key(),
        OwnedAgentId::new(environment_id, &theirs).storage_key(),
        "garbage".to_string(),
    ];
    let (candidates, settled) = triage(&keys, &assignment);

    assert_eq!(candidates, vec![OwnedAgentId::new(environment_id, &mine)]);
    assert_eq!(
        settled.iter().filter(|o| **o == Outcome::NotOwned).count(),
        1
    );
    assert_eq!(
        settled
            .iter()
            .filter(|o| **o == Outcome::Unparseable)
            .count(),
        1
    );
}

// --- the whole mechanism ------------------------------------------------------------------

struct Layers {
    oplog_service: Arc<dyn OplogService>,
    archives: Vec<Arc<dyn OplogArchiveService>>,
    indexed_storage: Arc<InMemoryIndexedStorage>,
}

/// The same stack as [`layers`], with every layer going through the returned wrapper, so a test
/// can count index reads as well as the sweeper's scans.
fn counting_layers() -> (Layers, Arc<FixedPages>) {
    let inner = Arc::new(InMemoryIndexedStorage::new());
    let storage = Arc::new(FixedPages {
        inner: inner.clone(),
        keys_per_page: 10,
        duplicate_pages: false,
        cancel_on_scan: std::sync::Mutex::new(None),
        cancel_on_last_id: std::sync::Mutex::new(None),
        last_ids: std::sync::atomic::AtomicU64::new(0),
        calls: std::sync::atomic::AtomicU64::new(0),
    });
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let compressed: Arc<dyn OplogArchiveService> = Arc::new(CompressedOplogArchiveService::new(
        storage.clone(),
        1,
        RetryConfig::default(),
    ));
    let blob: Arc<dyn OplogArchiveService> = Arc::new(BlobOplogArchiveService::new(
        blob_storage.clone(),
        storage.clone(),
        0,
        RetryConfig::default(),
    ));
    let layers = Layers {
        oplog_service: Arc::new(MultiLayerOplogService::new(
            Arc::new(futures::executor::block_on(PrimaryOplogService::new(
                storage.clone(),
                blob_storage.clone(),
                100,
                100,
                1024,
                32,
                RetryConfig::default(),
            ))),
            nev![compressed.clone(), blob.clone()],
            1000,
            1000,
        )),
        archives: vec![compressed, blob],
        indexed_storage: inner,
    };
    (layers, storage)
}

fn layers() -> Layers {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let compressed: Arc<dyn OplogArchiveService> = Arc::new(CompressedOplogArchiveService::new(
        indexed_storage.clone(),
        1,
        RetryConfig::default(),
    ));
    let blob: Arc<dyn OplogArchiveService> = Arc::new(BlobOplogArchiveService::new(
        blob_storage.clone(),
        indexed_storage.clone(),
        0,
        RetryConfig::default(),
    ));
    Layers {
        oplog_service: Arc::new(MultiLayerOplogService::new(
            Arc::new(futures::executor::block_on(PrimaryOplogService::new(
                indexed_storage.clone(),
                blob_storage.clone(),
                100,
                100,
                1024,
                32,
                RetryConfig::default(),
            ))),
            nev![compressed.clone(), blob.clone()],
            // High enough that the size trigger never fires.
            1000,
            1000,
        )),
        archives: vec![compressed, blob],
        indexed_storage,
    }
}

/// Hands back a fixed number of keys per page whatever it was asked for, as Redis may, and
/// forwards everything else.
#[derive(Debug)]
struct FixedPages {
    inner: Arc<InMemoryIndexedStorage>,
    keys_per_page: u64,
    /// Serves the whole namespace twice per walk, ignoring the resume token, as Redis `SCAN`
    /// may.
    duplicate_pages: bool,
    /// Cancelled once a page has been served, then disarmed.
    cancel_on_scan: std::sync::Mutex<Option<CancellationToken>>,
    /// Cancelled while the next index read is in flight, then disarmed.
    cancel_on_last_id: std::sync::Mutex<Option<CancellationToken>>,
    /// Counts index reads, which `OplogArchiveService::get_last_index` bottoms out in.
    last_ids: std::sync::atomic::AtomicU64,
    calls: std::sync::atomic::AtomicU64,
}

#[async_trait]
#[golem_async_trait::region_simple]
impl IndexedStorage for FixedPages {
    fn supports_release(&self) -> bool {
        self.inner.supports_release()
    }

    async fn claim_key_epoch(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        epoch: ShardEpoch,
    ) -> Result<crate::storage::indexed::EpochClaimToken, IndexedStorageError> {
        self.inner
            .claim_key_epoch(svc_name, api_name, namespace, key, epoch)
            .await
    }

    async fn exists_observed(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        observation: &AgentObservationSink,
    ) -> Result<bool, IndexedStorageError> {
        self.inner
            .exists_observed(svc_name, api_name, namespace, key, observation)
            .await
    }

    async fn read_observed(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        start_id: u64,
        end_id: u64,
        observation: &AgentObservationSink,
    ) -> Result<Vec<(u64, Vec<u8>)>, IndexedStorageError> {
        self.inner
            .read_observed(
                svc_name,
                api_name,
                entity_name,
                namespace,
                key,
                start_id,
                end_id,
                observation,
            )
            .await
    }

    async fn first_observed(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        observation: &AgentObservationSink,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError> {
        self.inner
            .first_observed(svc_name, api_name, entity_name, namespace, key, observation)
            .await
    }

    async fn last_observed(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        observation: &AgentObservationSink,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError> {
        self.inner
            .last_observed(svc_name, api_name, entity_name, namespace, key, observation)
            .await
    }

    async fn last_id_observed(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        observation: &AgentObservationSink,
    ) -> Result<Option<u64>, IndexedStorageError> {
        self.inner
            .last_id_observed(svc_name, api_name, entity_name, namespace, key, observation)
            .await
    }

    async fn closest_observed(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        id: u64,
        observation: &AgentObservationSink,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError> {
        self.inner
            .closest_observed(
                svc_name,
                api_name,
                entity_name,
                namespace,
                key,
                id,
                observation,
            )
            .await
    }

    async fn observe_agent(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        owned_agent_id: &OwnedAgentId,
    ) -> Result<crate::storage::indexed::AgentDataObservation, IndexedStorageError> {
        self.inner
            .observe_agent(svc_name, api_name, owned_agent_id)
            .await
    }

    async fn mark_sealed(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        state: &AgentIndexedState,
        epoch: ShardEpoch,
        fingerprint: golem_common::model::AgentFingerprint,
        superseded_marker: Option<crate::storage::indexed::SealMarker>,
    ) -> Result<(), IndexedStorageError> {
        self.inner
            .mark_sealed(
                svc_name,
                api_name,
                state,
                epoch,
                fingerprint,
                superseded_marker,
            )
            .await
    }

    async fn release_agent(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        state: &AgentIndexedState,
        epoch: ShardEpoch,
    ) -> Result<ReleaseAgentResult, IndexedStorageError> {
        self.inner
            .release_agent(svc_name, api_name, state, epoch)
            .await
    }

    async fn delete_agent(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        state: &AgentIndexedState,
        expected_epoch: Option<ShardEpoch>,
        retain_epoch: bool,
    ) -> Result<(), IndexedStorageError> {
        self.inner
            .delete_agent(svc_name, api_name, state, expected_epoch, retain_epoch)
            .await
    }

    async fn unseal_agent(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        state: &AgentIndexedState,
        epoch: ShardEpoch,
        record_epoch: ShardEpoch,
        valid_until: std::time::SystemTime,
        fingerprint: golem_common::model::AgentFingerprint,
    ) -> Result<UnsealAgentResult, IndexedStorageError> {
        self.inner
            .unseal_agent(
                svc_name,
                api_name,
                state,
                epoch,
                record_epoch,
                valid_until,
                fingerprint,
            )
            .await
    }

    async fn remove_key_epoch_if_empty(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        epoch: ShardEpoch,
    ) -> Result<bool, IndexedStorageError> {
        self.inner
            .remove_key_epoch_if_empty(svc_name, api_name, namespace, key, epoch)
            .await
    }

    async fn number_of_replicas(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
    ) -> Result<u8, IndexedStorageError> {
        self.inner.number_of_replicas(svc_name, api_name).await
    }

    async fn wait_for_replicas(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        replicas: u8,
        timeout: Duration,
    ) -> Result<u8, IndexedStorageError> {
        self.inner
            .wait_for_replicas(svc_name, api_name, replicas, timeout)
            .await
    }

    async fn exists(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<bool, IndexedStorageError> {
        self.inner.exists(svc_name, api_name, namespace, key).await
    }

    async fn scan_stable(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageMetaNamespace,
        prefix: Option<&str>,
        resume: Option<ScanResume>,
        _count: u64,
    ) -> Result<(Option<ScanResume>, Vec<String>), IndexedStorageError> {
        if self.duplicate_pages {
            let (_, keys) = self
                .inner
                .scan_stable(svc_name, api_name, namespace, prefix, None, 10_000)
                .await?;
            if let Some(token) = self.cancel_on_scan.lock().unwrap().take() {
                token.cancel();
            }
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return if call.is_multiple_of(2) {
                Ok((Some(ScanResume::Marker("again".to_string())), keys))
            } else {
                Ok((None, keys))
            };
        }
        let page = self
            .inner
            .scan_stable(
                svc_name,
                api_name,
                namespace,
                prefix,
                resume,
                self.keys_per_page,
            )
            .await;
        if let Some(token) = self.cancel_on_scan.lock().unwrap().take() {
            token.cancel();
        }
        page
    }

    async fn append(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        id: u64,
        value: Vec<u8>,
        expected_epoch: Option<golem_common::model::ShardEpoch>,
    ) -> Result<(), IndexedStorageError> {
        self.inner
            .append(
                svc_name,
                api_name,
                entity_name,
                namespace,
                key,
                id,
                value,
                expected_epoch,
            )
            .await
    }

    async fn append_many(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: &IndexedStorageNamespace,
        key: &str,
        pairs: Arc<[(u64, bytes::Bytes)]>,
        expected_epoch: Option<golem_common::model::ShardEpoch>,
    ) -> Result<(), IndexedStorageError> {
        self.inner
            .append_many(
                svc_name,
                api_name,
                entity_name,
                namespace,
                key,
                pairs,
                expected_epoch,
            )
            .await
    }

    async fn move_if_absent(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        source_namespace: IndexedStorageNamespace,
        source_key: &str,
        target_namespace: IndexedStorageNamespace,
        target_key: &str,
        expected_last_id: u64,
        expected_epoch: Option<golem_common::model::ShardEpoch>,
    ) -> Result<bool, IndexedStorageError> {
        self.inner
            .move_if_absent(
                svc_name,
                api_name,
                source_namespace,
                source_key,
                target_namespace,
                target_key,
                expected_last_id,
                expected_epoch,
            )
            .await
    }

    async fn set_key_epoch(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        epoch: golem_common::model::ShardEpoch,
        scope: crate::storage::indexed::KeyEpochScope<'_>,
        remove_if_absent: bool,
    ) -> Result<crate::storage::indexed::KeyEpochClaim, IndexedStorageError> {
        self.inner
            .set_key_epoch(
                svc_name,
                api_name,
                namespace,
                key,
                epoch,
                scope,
                remove_if_absent,
            )
            .await
    }

    async fn delete_with_epoch(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        expected_epoch: Option<ShardEpoch>,
        retain_epoch: bool,
    ) -> Result<(), IndexedStorageError> {
        self.inner
            .delete_with_epoch(
                svc_name,
                api_name,
                namespace,
                key,
                expected_epoch,
                retain_epoch,
            )
            .await
    }

    async fn length_observed(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        observation: &AgentObservationSink,
    ) -> Result<u64, IndexedStorageError> {
        self.inner
            .length_observed(svc_name, api_name, namespace, key, observation)
            .await
    }

    async fn length(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<u64, IndexedStorageError> {
        self.inner.length(svc_name, api_name, namespace, key).await
    }

    async fn delete(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<(), IndexedStorageError> {
        self.inner.delete(svc_name, api_name, namespace, key).await
    }

    async fn read(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        start_id: u64,
        end_id: u64,
    ) -> Result<Vec<(u64, Vec<u8>)>, IndexedStorageError> {
        self.inner
            .read(
                svc_name,
                api_name,
                entity_name,
                namespace,
                key,
                start_id,
                end_id,
            )
            .await
    }

    async fn first(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError> {
        self.inner
            .first(svc_name, api_name, entity_name, namespace, key)
            .await
    }

    async fn last(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError> {
        self.inner
            .last(svc_name, api_name, entity_name, namespace, key)
            .await
    }

    async fn last_id(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<Option<u64>, IndexedStorageError> {
        self.last_ids
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(token) = self.cancel_on_last_id.lock().unwrap().take() {
            token.cancel();
        }
        self.inner
            .last_id(svc_name, api_name, entity_name, namespace, key)
            .await
    }

    async fn closest(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        id: u64,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError> {
        self.inner
            .closest(svc_name, api_name, entity_name, namespace, key, id)
            .await
    }

    async fn drop_prefix(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        last_dropped_id: u64,
        expected_epoch: Option<ShardEpoch>,
    ) -> Result<(), IndexedStorageError> {
        self.inner
            .drop_prefix(
                svc_name,
                api_name,
                namespace,
                key,
                last_dropped_id,
                expected_epoch,
            )
            .await
    }

    async fn delete_empty_with_epoch(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        expected_epoch: Option<ShardEpoch>,
    ) -> Result<bool, IndexedStorageError> {
        self.inner
            .delete_empty_with_epoch(svc_name, api_name, namespace, key, expected_epoch)
            .await
    }
}

/// A stack with more layers below its source than one archive pass is allowed to walk.
fn deep_layers(compressed_levels: usize) -> Layers {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let mut archives: Vec<Arc<dyn OplogArchiveService>> = (1..=compressed_levels)
        .map(|level| {
            Arc::new(CompressedOplogArchiveService::new(
                indexed_storage.clone(),
                level,
                RetryConfig::default(),
            )) as Arc<dyn OplogArchiveService>
        })
        .collect();
    archives.push(Arc::new(BlobOplogArchiveService::new(
        blob_storage.clone(),
        indexed_storage.clone(),
        0,
        RetryConfig::default(),
    )));
    let mut stack = nev![archives[0].clone()];
    for archive in archives.iter().skip(1) {
        stack.push(archive.clone());
    }
    Layers {
        oplog_service: Arc::new(MultiLayerOplogService::new(
            Arc::new(futures::executor::block_on(PrimaryOplogService::new(
                indexed_storage.clone(),
                blob_storage.clone(),
                100,
                100,
                1024,
                32,
                RetryConfig::default(),
            ))),
            stack,
            1000,
            1000,
        )),
        archives,
        indexed_storage,
    }
}

fn metadata(agent_id: &AgentId, environment_id: EnvironmentId) -> AgentMetadata {
    AgentMetadata {
        standalone_tool: None,
        agent_id: *agent_id,
        component_id: component_id(),
        agent_type_name: None,
        canonical_key: None,
        constructor_parameters: None,
        owner_kind: OwnerKind::ComponentAgent,
        env: vec![],
        environment_id,
        created_by: AccountId::new(),
        created_by_email: AccountEmail::new("test@golem"),
        config: Vec::new(),
        created_at: Timestamp::now_utc(),
        parent: None,
        last_known_status: AgentStatusRecord::default(),
        fingerprint: AgentFingerprint::new(),
        agent_mode: AgentMode::Ephemeral,
        create_request: golem_common::model::oplog::CreateRequest::new(
            golem_common::model::oplog::CreateRequestKind::GetOrCreate,
            None,
            golem_common::model::caller::Caller::anonymous(),
            &golem_common::model::invocation_context::InvocationContextStack::fresh_rounded(),
        ),
    }
}

fn status_lock() -> read_only_lock::arc_swap::ReadOnlyView<AgentStatusRecord> {
    read_only_lock::arc_swap::ReadOnlyView::new(Arc::new(arc_swap::ArcSwap::from_pointee(
        AgentStatusRecord::default(),
    )))
}

fn execution_lock() -> read_only_lock::std::ReadOnlyLock<ExecutionStatus> {
    read_only_lock::std::ReadOnlyLock::new(Arc::new(RwLock::new(ExecutionStatus::Suspended {
        agent_mode: AgentMode::Ephemeral,
        timestamp: Timestamp::now_utc(),
    })))
}

/// Archives without building a `Worker`: it opens the oplog under the agent's lifecycle guard
/// and runs the same blocking steps as `Worker::archive_oplog` with `ArchiveWait::Finished`.
struct DirectAccess {
    oplog_service: Arc<dyn OplogService>,
    /// Shared, so a test can start running an agent between ticks.
    resident: Arc<std::sync::Mutex<HashSet<AgentId>>>,
    /// Agents whose archive call fails, the one cause of [`Outcome::ArchiveFailed`] a test
    /// double can force.
    refuse_archive: HashSet<AgentId>,
    /// Agents whose worker declines the archive.
    decline_archive: HashSet<AgentId>,
}

type ResidentSet = Arc<std::sync::Mutex<HashSet<AgentId>>>;

fn resident_set(agents: HashSet<AgentId>) -> ResidentSet {
    Arc::new(std::sync::Mutex::new(agents))
}

#[async_trait]
#[golem_async_trait::region_simple]
impl SchedulerWorkerAccess for DirectAccess {
    async fn delete_finished_invocation(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _fingerprint: AgentFingerprint,
    ) -> Result<Option<jiff::Timestamp>, WorkerExecutorError> {
        unreachable!("the sweep never deletes finished invocations")
    }

    async fn expire_durable_stream_session(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _target_agent_fingerprint: AgentFingerprint,
        _public_session_id: String,
        _session_key: InvocationId,
        _expected_deadline_millis: u64,
    ) -> Result<(), WorkerExecutorError> {
        unreachable!("the sweep never expires durable stream sessions")
    }

    async fn active_worker_fingerprint(
        &self,
        _owned_agent_id: &OwnedAgentId,
    ) -> Option<AgentFingerprint> {
        unreachable!("the sweep probes residency without refreshing the worker's TTL")
    }

    async fn worker_is_cached(&self, owned_agent_id: &OwnedAgentId) -> bool {
        self.resident
            .lock()
            .unwrap()
            .contains(&owned_agent_id.agent_id)
    }

    async fn activate_worker(
        &self,
        _owned_agent_id: &OwnedAgentId,
    ) -> Result<(), WorkerExecutorError> {
        unreachable!("the sweep never activates an agent")
    }

    async fn archive_oplog(
        &self,
        owned_agent_id: &OwnedAgentId,
        _last_oplog_index: OplogIndex,
        wait: ArchiveWait,
    ) -> Result<Option<bool>, WorkerExecutorError> {
        assert_eq!(
            wait,
            ArchiveWait::Finished,
            "the sweep waits for every transfer"
        );
        if self.refuse_archive.contains(&owned_agent_id.agent_id) {
            return Err(WorkerExecutorError::runtime("archive refused"));
        }
        if self.decline_archive.contains(&owned_agent_id.agent_id) {
            return Ok(None);
        }
        let mut lifecycle = self
            .oplog_service
            .lock_lifecycle(&owned_agent_id.agent_id)
            .await;
        let oplog = self
            .oplog_service
            .open(
                &mut lifecycle,
                owned_agent_id,
                AgentMode::Ephemeral,
                None,
                metadata(&owned_agent_id.agent_id, owned_agent_id.environment_id),
                status_lock(),
                execution_lock(),
                None,
            )
            .await
            .unwrap();
        Ok(match MultiLayerOplog::try_archive_blocking(&oplog).await {
            Ok(Some(more)) => Some(more),
            Ok(None) => EphemeralOplog::try_archive_blocking(&oplog)
                .await
                .map_err(WorkerExecutorError::runtime)?,
            Err(error) => return Err(WorkerExecutorError::runtime(error)),
        })
    }

    async fn enqueue_exact_existing(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _target_worker_fingerprint: AgentFingerprint,
        _delivery: crate::services::worker_activator::ExactExistingDelivery,
    ) -> Result<bool, WorkerExecutorError> {
        unreachable!("the sweep never enqueues invocations")
    }
}

fn all_shards() -> Arc<ShardServiceDefault> {
    let shard_service = Arc::new(ShardServiceDefault::new());
    shard_service.register(
        1,
        &HashMap::from([(ShardId::new(0), ShardEpoch(0))]),
        None,
        revision_of(MANAGER, 0),
        NonZeroUsize::MIN,
    );
    shard_service
}

fn build(
    layers: &Layers,
    config: OplogSweepConfig,
    shards: Arc<dyn ShardService>,
    resident: HashSet<AgentId>,
) -> Arc<OplogSweeper> {
    build_over(
        layers.indexed_storage.clone(),
        layers,
        config,
        shards,
        resident,
    )
}

/// The same, over a storage the test supplies, for the pages a backend can hand back.
fn build_over(
    indexed_storage: Arc<dyn IndexedStorage + Send + Sync>,
    layers: &Layers,
    config: OplogSweepConfig,
    shards: Arc<dyn ShardService>,
    resident: HashSet<AgentId>,
) -> Arc<OplogSweeper> {
    OplogSweeper::over_layers(
        config,
        indexed_storage,
        &layers.archives,
        shards,
        Arc::new(DirectAccess {
            oplog_service: layers.oplog_service.clone(),
            refuse_archive: HashSet::new(),
            decline_archive: HashSet::new(),
            resident: resident_set(resident),
        }),
    )
}

/// No tick loop: the test drives `sweep_once` itself.
fn manual() -> OplogSweepConfig {
    OplogSweepConfig {
        enabled: false,
        ..OplogSweepConfig::default()
    }
}

/// Leaves an ephemeral oplog in the compressed layer with nothing to drain it, which is the
/// state a crash between the last commit and `archive_ephemeral_oplog` leaves behind.
async fn stranded_ephemeral_oplog(
    layers: &Layers,
    agent_id: &AgentId,
    environment_id: EnvironmentId,
) {
    let owned_agent_id = OwnedAgentId::new(environment_id, agent_id);
    let oplog = layers
        .oplog_service
        .create(
            &mut layers.oplog_service.lock_lifecycle(agent_id).await,
            &owned_agent_id,
            AgentMode::Ephemeral,
            create_entry(agent_id, environment_id),
            metadata(agent_id, environment_id),
            status_lock(),
            execution_lock(),
            None,
        )
        .await
        .unwrap();
    oplog.add(OplogEntry::suspend()).await.unwrap();
    oplog.add(OplogEntry::exited()).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    drop(oplog);
}

#[test]
async fn the_bottom_layer_is_never_a_source() {
    let layers = layers();
    let sweeper = build(&layers, manual(), all_shards(), HashSet::new());

    // Two archives, one route: the blob layer receives entries and cannot enumerate its own.
    assert_eq!(sweeper.routes.len(), 1);
    assert_eq!(sweeper.routes[0].id, EPHEMERAL_L1);
}

#[test]
#[timeout("1m")]
async fn a_quiet_ephemeral_layer_is_archived_on_the_second_tick() {
    let layers = layers();
    let environment_id = EnvironmentId::new();
    let agent_id = agent(1);
    stranded_ephemeral_oplog(&layers, &agent_id, environment_id).await;
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let sweeper = build(&layers, manual(), all_shards(), HashSet::new());

    // Ephemeral entries start in the first lower layer, and the layer below is empty.
    assert_eq!(
        layers.archives[0]
            .get_last_index(&owned_agent_id, AgentMode::Ephemeral)
            .await
            .unwrap(),
        OplogIndex::from_u64(3)
    );
    assert_eq!(
        layers.archives[1]
            .get_last_index(&owned_agent_id, AgentMode::Ephemeral)
            .await
            .unwrap(),
        OplogIndex::NONE
    );

    // The first tick has nothing to compare against, so it only records the index.
    let first = sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(first.scanned(), 1);
    assert_eq!(first.route(EPHEMERAL_L1).count(Outcome::Waiting), 1);
    assert_eq!(first.archived(), 0);

    // The index has not moved, so the second tick archives.
    let second = sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(second.archived(), 1);

    // The entries changed layer, which is what "archived" has to mean.
    assert_eq!(
        layers.archives[0]
            .get_last_index(&owned_agent_id, AgentMode::Ephemeral)
            .await
            .unwrap(),
        OplogIndex::NONE
    );
    assert_eq!(
        layers.archives[1]
            .get_last_index(&owned_agent_id, AgentMode::Ephemeral)
            .await
            .unwrap(),
        OplogIndex::from_u64(3)
    );

    // An archived agent is dropped from the tracking table rather than left to grow it.
    assert!(sweeper.memo.lock().await.is_empty());

    // `drop_prefix` removes the key, so the layer no longer enumerates the agent at all.
    let third = sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(third.scanned(), 0);

    // Nothing was lost on the way down.
    let entries = layers
        .oplog_service
        .read_exact(
            &owned_agent_id,
            AgentMode::Ephemeral,
            OplogIndex::INITIAL,
            3,
        )
        .await
        .unwrap();
    assert_eq!(entries.len(), 3);
    assert!(matches!(
        entries.get(&OplogIndex::INITIAL),
        Some(OplogEntry::Create { .. })
    ));
}

#[test]
#[timeout("1m")]
async fn a_tick_cut_during_a_probe_still_archives_the_agent_it_probed() {
    // Read through the wrapper, so the index read is where the seam fires.
    let (layers, storage) = counting_layers();
    let environment_id = EnvironmentId::new();
    let agent_id = agent(1);
    stranded_ephemeral_oplog(&layers, &agent_id, environment_id).await;
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let sweeper = build_over(
        storage.clone(),
        &layers,
        manual(),
        all_shards(),
        HashSet::new(),
    );

    // Unarmed: the first tick only records the index.
    let first = sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(first.route(EPHEMERAL_L1).count(Outcome::Waiting), 1);

    // Armed. The gate is open, and the deadline lands while the agent's index is being read.
    let cut = CancellationToken::new();
    *storage.cancel_on_last_id.lock().unwrap() = Some(cut.clone());
    let second = sweeper.sweep_once(&cut).await;
    assert!(cut.is_cancelled(), "the deadline landed inside the probe");
    assert_eq!(
        second.archived(),
        1,
        "a read the tick paid for is acted on, not thrown away"
    );
    assert_eq!(
        layers.archives[0]
            .get_last_index(&owned_agent_id, AgentMode::Ephemeral)
            .await
            .unwrap(),
        OplogIndex::NONE
    );
    assert_eq!(
        layers.archives[1]
            .get_last_index(&owned_agent_id, AgentMode::Ephemeral)
            .await
            .unwrap(),
        OplogIndex::from_u64(3)
    );
}

/// Every tick is cut on its first index read and runs one agent at a time, and the layer still
/// drains at two ticks per agent.
#[test]
#[timeout("1m")]
async fn a_sweep_cut_on_every_tick_still_drains_the_layer() {
    let (layers, storage) = counting_layers();
    let environment_id = EnvironmentId::new();
    let agents: Vec<AgentId> = (0..4).map(|i| agent(100 + i as u128)).collect();
    for agent_id in &agents {
        stranded_ephemeral_oplog(&layers, agent_id, environment_id).await;
    }
    let sweeper = build_over(
        storage.clone(),
        &layers,
        OplogSweepConfig {
            max_concurrency: 1,
            ..manual()
        },
        all_shards(),
        HashSet::new(),
    );

    let mut ticks = 0;
    let mut archived = 0;
    while archived < agents.len() {
        assert!(
            ticks < 2 * agents.len() + 2,
            "{} of {} agents archived after {ticks} ticks, each cut on its first read",
            archived,
            agents.len()
        );
        let cut = CancellationToken::new();
        *storage.cancel_on_last_id.lock().unwrap() = Some(cut.clone());
        let report = sweeper.sweep_once(&cut).await;
        assert!(cut.is_cancelled(), "tick {ticks} was not cut");
        archived += report.archived() as usize;
        ticks += 1;
    }
    for agent_id in &agents {
        let owned_agent_id = OwnedAgentId::new(environment_id, agent_id);
        assert_eq!(
            layers.archives[0]
                .get_last_index(&owned_agent_id, AgentMode::Ephemeral)
                .await
                .unwrap(),
            OplogIndex::NONE,
            "{agent_id} is still in the layer"
        );
        assert_eq!(
            layers.archives[1]
                .get_last_index(&owned_agent_id, AgentMode::Ephemeral)
                .await
                .unwrap(),
            OplogIndex::from_u64(3)
        );
    }
}

#[test]
#[timeout("1m")]
async fn a_tick_cut_before_a_pages_agents_leaves_them_for_the_next_pass() {
    let layers = layers();
    let environment_id = EnvironmentId::new();
    let agent_id = agent(1);
    stranded_ephemeral_oplog(&layers, &agent_id, environment_id).await;
    let storage = pages_of(&layers);
    let sweeper = build_over(
        storage.clone(),
        &layers,
        manual(),
        all_shards(),
        HashSet::new(),
    );

    let first = sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(first.route(EPHEMERAL_L1).count(Outcome::Waiting), 1);

    // The deadline lands as soon as the page is served, before any agent on it is started.
    let cut = CancellationToken::new();
    *storage.cancel_on_scan.lock().unwrap() = Some(cut.clone());
    let second = sweeper.sweep_once(&cut).await;
    assert_eq!(
        second.route(EPHEMERAL_L1),
        RouteReport {
            scanned: 1,
            truncated: true,
            ..RouteReport::default()
        },
        "walked one key, decided nothing about it, and reports the tick as cut"
    );

    let third = sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(
        third.archived(),
        1,
        "the sighting from before the cut pass still opens the gate"
    );
}

fn pages_of(layers: &Layers) -> Arc<FixedPages> {
    Arc::new(FixedPages {
        inner: layers.indexed_storage.clone(),
        keys_per_page: 10,
        duplicate_pages: false,
        cancel_on_scan: std::sync::Mutex::new(None),
        cancel_on_last_id: std::sync::Mutex::new(None),
        last_ids: std::sync::atomic::AtomicU64::new(0),
        calls: std::sync::atomic::AtomicU64::new(0),
    })
}

/// Charging the other outcomes would let resident or emptied agents exhaust the allowance
/// without moving anything.
#[test]
fn only_an_archive_attempt_costs_archive_budget() {
    for outcome in [Outcome::Archived, Outcome::Declined, Outcome::ArchiveFailed] {
        assert!(outcome.reached_the_store(), "{outcome:?}");
    }
    for outcome in [
        Outcome::Unparseable,
        Outcome::NotOwned,
        Outcome::Empty,
        Outcome::Waiting,
        Outcome::Resident,
    ] {
        assert!(!outcome.reached_the_store(), "{outcome:?}");
    }
}

/// Puts an agent's entries straight into one archive layer. A sweep drains through every layer
/// in one visit, so a deeper level has nothing to scan unless seeded.
async fn seed_layer(
    archive: &Arc<dyn OplogArchiveService>,
    agent_id: &AgentId,
    environment_id: EnvironmentId,
) {
    let owned_agent_id = OwnedAgentId::new(environment_id, agent_id);
    let layer = archive
        .open(
            &owned_agent_id,
            AgentMode::Ephemeral,
            None,
            golem_common::model::AgentFingerprint::new(),
        )
        .await
        .unwrap();
    layer
        .append(&[
            (OplogIndex::INITIAL, create_entry(agent_id, environment_id)),
            (OplogIndex::from_u64(2), OplogEntry::exited()),
        ])
        .await
        .unwrap();
}

/// Without this charge, a stack with several source layers would do a whole tick's work per
/// route.
#[test]
#[timeout("1m")]
async fn what_one_route_spends_comes_off_the_next_routes_share() {
    let layers = deep_layers(2);
    let environment_id = EnvironmentId::new();
    seed_layer(&layers.archives[1], &agent(1), environment_id).await;
    seed_layer(&layers.archives[0], &agent(2), environment_id).await;

    let sweeper = build(
        &layers,
        OplogSweepConfig {
            // One key for the whole tick, so the first route to find something spends it all.
            max_scanned_per_tick: 1,
            ..manual()
        },
        all_shards(),
        HashSet::new(),
    );
    assert_eq!(sweeper.routes.len(), 2);
    let deepest = sweeper.routes[0].id;
    let shallowest = sweeper.routes[1].id;

    let first = sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(first.scanned(), 1, "one key, as configured");
    assert_eq!(
        first.routes.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        vec![deepest],
        "the second route could not be afforded once the first had spent the budget"
    );
    assert_eq!(
        *sweeper.route_cursor.lock().await,
        1,
        "so the next tick starts with it"
    );

    let second = sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(
        second.routes.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        vec![shallowest]
    );
    assert_eq!(second.scanned(), 1);
    assert_eq!(*sweeper.route_cursor.lock().await, 0);
}

/// A failed archive will be attempted again, so it spends the tick's archive budget like a
/// successful one.
#[test]
#[timeout("1m")]
async fn a_failed_archive_costs_the_tick_what_a_successful_one_costs() {
    let layers = deep_layers(2);
    let environment_id = EnvironmentId::new();
    let deep_agent = agent(1);
    seed_layer(&layers.archives[1], &deep_agent, environment_id).await;
    seed_layer(&layers.archives[0], &agent(2), environment_id).await;

    let sweeper = OplogSweeper::over_layers(
        OplogSweepConfig {
            // One archive for the whole tick, shared between the two routes.
            max_archives_per_tick: 1,
            ..manual()
        },
        layers.indexed_storage.clone(),
        &layers.archives,
        all_shards(),
        Arc::new(DirectAccess {
            oplog_service: layers.oplog_service.clone(),
            // So the deeper agent reaches `archive_agent` and fails there.
            refuse_archive: HashSet::from([deep_agent]),
            decline_archive: HashSet::new(),
            resident: resident_set(HashSet::new()),
        }),
    );
    let deepest = sweeper.routes[0].id;

    // Both routes only record an index on the first tick, so neither spends an archive.
    let first = sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(
        first.routes.len(),
        2,
        "no archive was spent, so both routes could still be afforded"
    );

    let second = sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(
        second.route(deepest).count(Outcome::ArchiveFailed),
        1,
        "the deeper route spent an archive attempt and moved nothing"
    );
    assert_eq!(second.archived(), 0, "and archived nothing at all");
    assert_eq!(
        second.routes.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        vec![deepest],
        "yet the tick's archive budget is spent, so the second route did not run"
    );
}

#[test]
#[timeout("1m")]
async fn a_tick_that_stops_early_starts_the_next_one_where_it_stopped() {
    let layers = deep_layers(2);
    let storage = Arc::new(FixedPages {
        inner: layers.indexed_storage.clone(),
        keys_per_page: 10,
        duplicate_pages: false,
        cancel_on_scan: std::sync::Mutex::new(None),
        cancel_on_last_id: std::sync::Mutex::new(None),
        last_ids: std::sync::atomic::AtomicU64::new(0),
        calls: std::sync::atomic::AtomicU64::new(0),
    });
    let sweeper = build_over(
        storage.clone(),
        &layers,
        manual(),
        all_shards(),
        HashSet::new(),
    );
    assert_eq!(
        sweeper.routes.len(),
        2,
        "two compressed sources over a blob bottom"
    );

    // Cut during the first route, so the second is never reached.
    let cut = CancellationToken::new();
    *storage.cancel_on_scan.lock().unwrap() = Some(cut.clone());
    let first = sweeper.sweep_once(&cut).await;
    assert_eq!(first.routes.len(), 1);
    assert_eq!(first.routes[0].0, sweeper.routes[0].id);
    assert_eq!(
        *sweeper.route_cursor.lock().await,
        1,
        "so the next tick begins with the route this one skipped"
    );

    let second = sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(second.routes.len(), 1);
    assert_eq!(
        second.routes[0].0, sweeper.routes[1].id,
        "the skipped route, not the one that already ran"
    );
    assert_eq!(
        *sweeper.route_cursor.lock().await,
        0,
        "and a tick that reaches the end of the stack starts the next one at the top"
    );

    // The deepest source still runs first within a tick.
    let third = sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(
        third.routes.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        vec![sweeper.routes[0].id, sweeper.routes[1].id]
    );
}

#[test]
#[timeout("1m")]
async fn an_agent_invoked_a_second_time_is_still_archived() {
    // After the first archive step moves `Create` down a layer, a second invocation leaves
    // entries above `OplogIndex::INITIAL` with no `Create`, which is normal for an agent
    // invoked twice.
    let layers = layers();
    let environment_id = EnvironmentId::new();
    let agent_id = agent(1);
    stranded_ephemeral_oplog(&layers, &agent_id, environment_id).await;
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let sweeper = build(&layers, manual(), all_shards(), HashSet::new());

    sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(
        sweeper
            .sweep_once(&CancellationToken::new())
            .await
            .archived(),
        1,
        "first lifetime"
    );

    let oplog = layers
        .oplog_service
        .open(
            &mut layers.oplog_service.lock_lifecycle(&agent_id).await,
            &owned_agent_id,
            AgentMode::Ephemeral,
            None,
            metadata(&agent_id, environment_id),
            status_lock(),
            execution_lock(),
            None,
        )
        .await
        .unwrap();
    oplog.add(OplogEntry::suspend()).await.unwrap();
    oplog.add(OplogEntry::exited()).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    drop(oplog);

    let stranded = layers.archives[0]
        .read_source(
            &owned_agent_id,
            AgentMode::Ephemeral,
            OplogIndex::INITIAL,
            1,
        )
        .await
        .unwrap();
    assert!(
        stranded.is_empty(),
        "the second lifetime must not start at OplogIndex::INITIAL, or this proves nothing"
    );

    sweeper.sweep_once(&CancellationToken::new()).await;
    let second = sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(second.archived(), 1, "second lifetime");
    assert_eq!(
        layers.archives[0]
            .get_last_index(&owned_agent_id, AgentMode::Ephemeral)
            .await
            .unwrap(),
        OplogIndex::NONE
    );
}

#[test]
async fn a_key_handed_back_twice_in_one_pass_does_not_clear_the_gate() {
    let layers = layers();
    let environment_id = EnvironmentId::new();
    let agent_id = agent(1);
    stranded_ephemeral_oplog(&layers, &agent_id, environment_id).await;

    let sweeper = build_over(
        Arc::new(FixedPages {
            inner: layers.indexed_storage.clone(),
            keys_per_page: 1,
            duplicate_pages: true,
            cancel_on_scan: std::sync::Mutex::new(None),
            cancel_on_last_id: std::sync::Mutex::new(None),
            last_ids: std::sync::atomic::AtomicU64::new(0),
            calls: std::sync::atomic::AtomicU64::new(0),
        }),
        &layers,
        manual(),
        all_shards(),
        HashSet::new(),
    );

    // One tick, two pages, the same key on both: two sightings from one pass open nothing.
    let first = sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(first.route(EPHEMERAL_L1).count(Outcome::Waiting), 2);
    assert_eq!(
        first.archived(),
        0,
        "a duplicate satisfied the gate the pass had just opened"
    );

    // The pass ended, so the next one carries a sighting from before it and the gate opens.
    let second = sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(second.archived(), 1);
}

#[test]
async fn an_agent_that_cannot_be_archived_keeps_the_gate_it_passed() {
    let layers = layers();
    let environment_id = EnvironmentId::new();
    let agent_id = agent(1);
    stranded_ephemeral_oplog(&layers, &agent_id, environment_id).await;

    // A failed archive keeps the sighting that passed the gate, or `finish_pass` would drop it
    // and the agent would restart its gate every pass.
    let sweeper = OplogSweeper::over_layers(
        manual(),
        layers.indexed_storage.clone(),
        &layers.archives,
        all_shards(),
        Arc::new(DirectAccess {
            oplog_service: layers.oplog_service.clone(),
            refuse_archive: HashSet::from([agent_id]),
            decline_archive: HashSet::new(),
            resident: resident_set(HashSet::new()),
        }),
    );

    // The first tick records the index; every later tick reaches the archive and fails there.
    sweeper.sweep_once(&CancellationToken::new()).await;
    for tick in 2..=5 {
        let report = sweeper.sweep_once(&CancellationToken::new()).await;
        assert_eq!(
            report.route(EPHEMERAL_L1).count(Outcome::ArchiveFailed),
            1,
            "tick {tick} should still be trying to archive"
        );
        assert_eq!(
            report.route(EPHEMERAL_L1).count(Outcome::Waiting),
            0,
            "tick {tick} lost the sighting and restarted the quiet gate"
        );
    }
}

#[test]
async fn a_declined_archive_moves_nothing_and_is_asked_again() {
    let layers = layers();
    let environment_id = EnvironmentId::new();
    let agent_id = agent(1);
    stranded_ephemeral_oplog(&layers, &agent_id, environment_id).await;

    let sweeper = OplogSweeper::over_layers(
        manual(),
        layers.indexed_storage.clone(),
        &layers.archives,
        all_shards(),
        Arc::new(DirectAccess {
            oplog_service: layers.oplog_service.clone(),
            refuse_archive: HashSet::new(),
            decline_archive: HashSet::from([agent_id]),
            resident: resident_set(HashSet::new()),
        }),
    );

    // No worker stays cached, as when the agent no longer exists, so the next pass asks again.
    sweeper.sweep_once(&CancellationToken::new()).await;
    for tick in 2..=3 {
        let report = sweeper.sweep_once(&CancellationToken::new()).await;
        assert_eq!(
            report.route(EPHEMERAL_L1).count(Outcome::Declined),
            1,
            "tick {tick} should still be asking the worker"
        );
        assert_eq!(report.archived(), 0);
    }
    assert_ne!(
        layers.archives[0]
            .get_last_index(
                &OwnedAgentId::new(environment_id, &agent_id),
                AgentMode::Ephemeral
            )
            .await
            .unwrap(),
        OplogIndex::NONE,
        "the entries stay in the layer"
    );
}

#[test]
async fn an_agent_this_executor_is_running_is_left_alone() {
    let layers = layers();
    let environment_id = EnvironmentId::new();
    let agent_id = agent(1);
    stranded_ephemeral_oplog(&layers, &agent_id, environment_id).await;
    let sweeper = build(&layers, manual(), all_shards(), HashSet::from([agent_id]));

    // Residency is decided in memory, so it lands on the first tick.
    let first = sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(first.route(EPHEMERAL_L1).count(Outcome::Resident), 1);
    assert_eq!(first.archived(), 0);

    // And nothing about a running agent is remembered, because it was never a candidate.
    assert!(sweeper.memo.lock().await.is_empty());

    let second = sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(second.route(EPHEMERAL_L1).count(Outcome::Resident), 1);
    assert_eq!(second.archived(), 0);
}

/// Appends to an agent's oplog so its last index keeps moving.
async fn keep_moving(layers: &Layers, agent_id: &AgentId, environment_id: EnvironmentId) {
    let oplog = layers
        .oplog_service
        .open(
            &mut layers.oplog_service.lock_lifecycle(agent_id).await,
            &OwnedAgentId::new(environment_id, agent_id),
            AgentMode::Ephemeral,
            None,
            metadata(agent_id, environment_id),
            status_lock(),
            execution_lock(),
            None,
        )
        .await
        .unwrap();
    oplog.add(OplogEntry::suspend()).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    drop(oplog);
}

#[test]
async fn a_completed_pass_drops_the_agents_that_left_the_layer() {
    // An agent seen once and then drained by its own teardown never returns, so its entry has
    // to go when a pass completes.
    let layers = layers();
    let environment_id = EnvironmentId::new();
    let transient = agent(1);
    let staying = agent(2);
    stranded_ephemeral_oplog(&layers, &transient, environment_id).await;
    stranded_ephemeral_oplog(&layers, &staying, environment_id).await;

    let sweeper = build(&layers, manual(), all_shards(), HashSet::new());

    sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(sweeper.memo.lock().await.len(), 2, "both were remembered");

    // The transient agent's own teardown drains its layer, exactly as
    // `archive_ephemeral_oplog` does, and its key disappears.
    layers.archives[0]
        .delete(
            &OwnedAgentId::new(environment_id, &transient),
            AgentMode::Ephemeral,
            None,
        )
        .await
        .unwrap();

    // The other agent keeps working, so every pass sees it and it stays tracked.
    keep_moving(&layers, &staying, environment_id).await;
    sweeper.sweep_once(&CancellationToken::new()).await;

    assert_eq!(
        sweeper.memo.lock().await.len(),
        2,
        "a pass gets one pass of grace: a concurrent drain can remove a key a tick had already \
             walked past, so the first pass that misses an agent does not condemn it"
    );

    keep_moving(&layers, &staying, environment_id).await;
    sweeper.sweep_once(&CancellationToken::new()).await;

    let memo = sweeper.memo.lock().await;
    assert_eq!(
        memo.len(),
        1,
        "the drained agent must not be tracked forever"
    );
    assert!(memo.contains_key(&(EPHEMERAL_L1, OwnedAgentId::new(environment_id, &staying))));
}

#[test]
async fn an_agent_on_another_shard_is_left_alone() {
    let layers = layers();
    let environment_id = EnvironmentId::new();
    let agent_id = agent(1);
    stranded_ephemeral_oplog(&layers, &agent_id, environment_id).await;

    let shards = Arc::new(ShardServiceDefault::new());
    shards.register(
        4,
        &HashMap::new(),
        None,
        revision_of(MANAGER, 0),
        NonZeroUsize::MIN,
    );
    let sweeper = build(&layers, manual(), shards, HashSet::new());

    sweeper.sweep_once(&CancellationToken::new()).await;
    let second = sweeper.sweep_once(&CancellationToken::new()).await;

    assert_eq!(second.route(EPHEMERAL_L1).count(Outcome::NotOwned), 1);
    assert_eq!(second.archived(), 0);
}

#[test]
async fn a_reshard_drops_the_tracking_entries_it_no_longer_owns() {
    let layers = layers();
    let environment_id = EnvironmentId::new();
    let agent_id = agent(1);
    stranded_ephemeral_oplog(&layers, &agent_id, environment_id).await;

    let shards = all_shards();
    let sweeper = build(&layers, manual(), shards.clone(), HashSet::new());

    sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(sweeper.memo.lock().await.len(), 1);

    // The shard moves to another executor before the agent ever went quiet for us.
    shards
        .assign_shards(
            4,
            &HashMap::new(),
            revision_of(MANAGER, 1),
            NonZeroUsize::MIN,
        )
        .expect("assignment");
    sweeper.sweep_once(&CancellationToken::new()).await;

    assert!(
        sweeper.memo.lock().await.is_empty(),
        "a tracking entry for an agent we no longer own must not be kept"
    );
}

#[test]
async fn a_budgeted_tick_resumes_where_it_stopped() {
    let layers = layers();
    let environment_id = EnvironmentId::new();
    let agents: Vec<AgentId> = (0..3).map(|i| agent(100 + i as u128)).collect();
    for agent_id in &agents {
        stranded_ephemeral_oplog(&layers, agent_id, environment_id).await;
    }

    // One key per scan and per tick. Nothing is archived, so the cursor stays valid.
    let sweeper = build(
        &layers,
        OplogSweepConfig {
            enabled: false,
            page_size: 1,
            max_scanned_per_tick: 1,
            ..OplogSweepConfig::default()
        },
        all_shards(),
        HashSet::new(),
    );

    let mut seen = 0;
    for _ in 0..3 {
        let report = sweeper.sweep_once(&CancellationToken::new()).await;
        assert!(report.route(EPHEMERAL_L1).truncated);
        seen += report.route(EPHEMERAL_L1).scanned;
    }

    assert_eq!(
        seen, 3,
        "each tick carried on rather than revisiting the first"
    );
    assert_eq!(sweeper.memo.lock().await.len(), 3);
}

#[test]
#[timeout("1m")]
async fn the_archive_budget_stops_a_tick() {
    let layers = layers();
    let environment_id = EnvironmentId::new();
    for i in 0..2 {
        stranded_ephemeral_oplog(&layers, &agent(100 + i as u128), environment_id).await;
    }

    let sweeper = build(
        &layers,
        OplogSweepConfig {
            enabled: false,
            page_size: 1,
            max_archives_per_tick: 1,
            ..OplogSweepConfig::default()
        },
        all_shards(),
        HashSet::new(),
    );

    // Two ticks to make both agents quiet, then a tick that may archive only one of them.
    sweeper.sweep_once(&CancellationToken::new()).await;
    sweeper.sweep_once(&CancellationToken::new()).await;
    let budgeted = sweeper.sweep_once(&CancellationToken::new()).await;

    assert_eq!(budgeted.archived(), 1);
    assert!(budgeted.route(EPHEMERAL_L1).truncated);
}

#[test]
#[timeout("1m")]
async fn one_tick_archives_every_quiet_agent_across_pages() {
    let layers = layers();
    let environment_id = EnvironmentId::new();
    for i in 0..4 {
        stranded_ephemeral_oplog(&layers, &agent(100 + i as u128), environment_id).await;
    }

    // One key per page, so a tick pages four times before archiving. Every agent it walked is
    // archived, not just those on its last page.
    let sweeper = build(
        &layers,
        OplogSweepConfig {
            enabled: false,
            page_size: 1,
            ..OplogSweepConfig::default()
        },
        all_shards(),
        HashSet::new(),
    );

    let first = sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(first.archived(), 0, "nothing is quiet on a first sighting");
    assert_eq!(first.route(EPHEMERAL_L1).count(Outcome::Waiting), 4);

    let second = sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(
        second.archived(),
        4,
        "every agent the scan walked was archived, not just the first page's"
    );
    assert!(sweeper.memo.lock().await.is_empty());
}

#[test]
#[timeout("1m")]
async fn a_full_tracking_table_declines_an_agent_rather_than_forgetting_every_agent() {
    let layers = layers();
    let environment_id = EnvironmentId::new();
    for i in 0..2 {
        stranded_ephemeral_oplog(&layers, &agent(100 + i as u128), environment_id).await;
    }

    // Room for one agent and two agents to track. Clearing the table on overflow would drop the
    // first agent's sighting, and neither would ever get a second.
    let sweeper = build(
        &layers,
        OplogSweepConfig {
            enabled: false,
            max_tracked_agents: 1,
            ..OplogSweepConfig::default()
        },
        all_shards(),
        HashSet::new(),
    );

    let first = sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(first.archived(), 0);
    assert_eq!(sweeper.memo.lock().await.len(), 1, "the bound holds");

    let second = sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(
        second.archived(),
        1,
        "the agent that was tracked kept its sighting and qualified"
    );
}

#[test]
async fn a_tick_never_scans_past_its_budget() {
    let layers = layers();
    let environment_id = EnvironmentId::new();
    for i in 0..10 {
        stranded_ephemeral_oplog(&layers, &agent(100 + i as u128), environment_id).await;
    }

    // A page far larger than the budget, so the tick has to ask the scan for less than a full
    // page. Trimming the page afterwards would advance the cursor past keys nothing read.
    let sweeper = build(
        &layers,
        OplogSweepConfig {
            enabled: false,
            page_size: 128,
            max_scanned_per_tick: 3,
            ..OplogSweepConfig::default()
        },
        all_shards(),
        HashSet::new(),
    );

    let first = sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(first.scanned(), 3, "the budget is exact, not a floor");
    assert!(first.route(EPHEMERAL_L1).truncated);

    // And the keys it did not reach are still waiting for the next tick.
    let second = sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(second.scanned(), 3);
    assert_eq!(sweeper.memo.lock().await.len(), 6);
}

/// A layer that reports more work below it than the stack can hold: `drop_prefix` does not
/// drop, and the layer below swallows the repeated appends a real indexed layer would refuse.
#[derive(Debug)]
struct Miscounting {
    inner: Arc<dyn OplogArchiveService>,
    keeps_entries: bool,
    appends: Arc<std::sync::atomic::AtomicU64>,
}

#[async_trait]
#[golem_async_trait::region_simple]
impl OplogArchiveService for Miscounting {
    fn open_after_claim(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        claim: &ReconciledEpochClaim,
        fingerprint: AgentFingerprint,
    ) -> OplogArchiveResult<Arc<dyn OplogArchive + Send + Sync>> {
        Ok(Arc::new(MiscountingArchive {
            inner: self.inner.open_after_claim(id, mode, claim, fingerprint)?,
            keeps_entries: self.keeps_entries,
            appends: self.appends.clone(),
        }))
    }

    async fn open_with_claim(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        epoch: ShardEpoch,
        fingerprint: AgentFingerprint,
    ) -> OplogArchiveResult<(Arc<dyn OplogArchive + Send + Sync>, Option<EpochClaimToken>)> {
        let (inner, claim) = self
            .inner
            .open_with_claim(id, mode, epoch, fingerprint)
            .await?;
        Ok((
            Arc::new(MiscountingArchive {
                inner,
                keeps_entries: self.keeps_entries,
                appends: self.appends.clone(),
            }),
            claim,
        ))
    }

    async fn get_last_index_claimed(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        claim: EpochClaimToken,
        observation: &AgentObservationSink,
    ) -> OplogArchiveResult<(OplogIndex, ReconciledEpochClaim)> {
        self.inner
            .get_last_index_claimed(id, mode, claim, observation)
            .await
    }

    async fn read_source_observed(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        idx: OplogIndex,
        n: u64,
        observation: &AgentObservationSink,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, OplogReadError> {
        self.inner
            .read_source_observed(id, mode, idx, n, observation)
            .await
    }

    async fn exists_observed(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        observation: &AgentObservationSink,
    ) -> OplogArchiveResult<bool> {
        self.inner.exists_observed(id, mode, observation).await
    }

    async fn get_last_index_observed(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        observation: &AgentObservationSink,
    ) -> OplogArchiveResult<OplogIndex> {
        self.inner
            .get_last_index_observed(id, mode, observation)
            .await
    }

    async fn open(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        shard_epoch: Option<ShardEpoch>,
        fingerprint: golem_common::model::AgentFingerprint,
    ) -> OplogArchiveResult<Arc<dyn OplogArchive + Send + Sync>> {
        Ok(Arc::new(MiscountingArchive {
            inner: self
                .inner
                .open(owned_agent_id, agent_mode, shard_epoch, fingerprint)
                .await?,
            keeps_entries: self.keeps_entries,
            appends: self.appends.clone(),
        }))
    }

    async fn open_fresh(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        shard_epoch: Option<ShardEpoch>,
        fingerprint: golem_common::model::AgentFingerprint,
    ) -> OplogArchiveResult<Arc<dyn OplogArchive + Send + Sync>> {
        Ok(Arc::new(MiscountingArchive {
            inner: self
                .inner
                .open_fresh(owned_agent_id, agent_mode, shard_epoch, fingerprint)
                .await?,
            keeps_entries: self.keeps_entries,
            appends: self.appends.clone(),
        }))
    }

    async fn assert_owning_epoch(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        expected_epoch: ShardEpoch,
    ) -> Result<(), OplogError> {
        self.inner
            .assert_owning_epoch(owned_agent_id, agent_mode, expected_epoch)
            .await
    }

    async fn delete(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        expected_epoch: Option<ShardEpoch>,
    ) -> Result<(), OplogError> {
        self.inner
            .delete(owned_agent_id, agent_mode, expected_epoch)
            .await
    }

    async fn read_source(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        idx: OplogIndex,
        n: u64,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, OplogReadError> {
        self.inner
            .read_source(owned_agent_id, agent_mode, idx, n)
            .await
    }

    async fn exists(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
    ) -> OplogArchiveResult<bool> {
        self.inner.exists(owned_agent_id, agent_mode).await
    }

    async fn scan_for_type(
        &self,
        environment_id: &EnvironmentId,
        type_id: golem_common::model::type_id::TypeId,
        modes: Option<AgentMode>,
        cursor: golem_common::model::ScanCursor,
        count: u64,
    ) -> Result<(golem_common::model::ScanCursor, Vec<OwnedAgentId>), WorkerExecutorError> {
        self.inner
            .scan_for_type(environment_id, type_id, modes, cursor, count)
            .await
    }

    async fn get_last_index(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
    ) -> OplogArchiveResult<OplogIndex> {
        self.inner.get_last_index(owned_agent_id, agent_mode).await
    }

    fn scan_namespace(&self, agent_mode: AgentMode) -> Option<IndexedStorageMetaNamespace> {
        self.inner.scan_namespace(agent_mode)
    }
}

#[derive(Debug)]
struct MiscountingArchive {
    inner: Arc<dyn OplogArchive + Send + Sync>,
    keeps_entries: bool,
    appends: Arc<std::sync::atomic::AtomicU64>,
}

#[async_trait]
#[golem_async_trait::region_simple]
impl OplogArchive for MiscountingArchive {
    async fn read_source(
        &self,
        idx: OplogIndex,
        n: u64,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, OplogReadError> {
        self.inner.read_source(idx, n).await
    }

    async fn append(&self, chunk: &[(OplogIndex, OplogEntry)]) -> Result<u64, OplogError> {
        self.appends
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.keeps_entries {
            self.inner.append(chunk).await
        } else {
            Ok(0)
        }
    }

    async fn verify_persisted(
        &self,
        entries: &[(OplogIndex, OplogEntry)],
    ) -> OplogArchiveResult<()> {
        if self.keeps_entries {
            self.inner.verify_persisted(entries).await
        } else {
            Ok(())
        }
    }

    async fn current_oplog_index(&self) -> OplogArchiveResult<OplogIndex> {
        self.inner.current_oplog_index().await
    }

    async fn drop_prefix(&self, last_dropped_id: OplogIndex) -> Result<u64, OplogError> {
        if self.keeps_entries {
            Ok(0)
        } else {
            self.inner.drop_prefix(last_dropped_id).await
        }
    }

    async fn length(&self) -> OplogArchiveResult<u64> {
        self.inner.length().await
    }

    async fn length_observed(&self, observation: &AgentObservationSink) -> OplogArchiveResult<u64> {
        self.inner.length_observed(observation).await
    }

    async fn get_last_index(&self) -> OplogArchiveResult<OplogIndex> {
        self.inner.get_last_index().await
    }
}

#[test]
#[timeout("1m")]
async fn a_layer_that_keeps_reporting_more_work_is_stopped_at_the_step_bound() {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let appends = Arc::new(std::sync::atomic::AtomicU64::new(0));
    // Level 1 never empties, so every step moves it again; level 2 swallows what it is
    // handed, so the repeat lands nowhere; blob is the bottom that makes level 2 a source.
    let sticky: Arc<dyn OplogArchiveService> = Arc::new(Miscounting {
        inner: Arc::new(CompressedOplogArchiveService::new(
            indexed_storage.clone(),
            1,
            RetryConfig::default(),
        )),
        keeps_entries: true,
        appends: Arc::new(std::sync::atomic::AtomicU64::new(0)),
    });
    let sink: Arc<dyn OplogArchiveService> = Arc::new(Miscounting {
        inner: Arc::new(CompressedOplogArchiveService::new(
            indexed_storage.clone(),
            2,
            RetryConfig::default(),
        )),
        keeps_entries: false,
        appends: appends.clone(),
    });
    let blob: Arc<dyn OplogArchiveService> = Arc::new(BlobOplogArchiveService::new(
        blob_storage.clone(),
        indexed_storage.clone(),
        0,
        RetryConfig::default(),
    ));
    let layers = Layers {
        oplog_service: Arc::new(MultiLayerOplogService::new(
            Arc::new(futures::executor::block_on(PrimaryOplogService::new(
                indexed_storage.clone(),
                blob_storage.clone(),
                100,
                100,
                1024,
                32,
                RetryConfig::default(),
            ))),
            nev![sticky.clone(), sink.clone(), blob.clone()],
            1000,
            1000,
        )),
        archives: vec![sticky, sink, blob],
        indexed_storage,
    };
    let environment_id = EnvironmentId::new();
    let agent_id = agent(1);
    stranded_ephemeral_oplog(&layers, &agent_id, environment_id).await;
    let sweeper = build(&layers, manual(), all_shards(), HashSet::new());

    sweeper.sweep_once(&CancellationToken::new()).await;
    let second = sweeper.sweep_once(&CancellationToken::new()).await;

    assert_eq!(second.route(EPHEMERAL_L1).count(Outcome::ArchiveFailed), 1);
    assert_eq!(second.archived(), 0, "moved nothing to completion");
    assert_eq!(
        appends.load(std::sync::atomic::Ordering::SeqCst),
        u64::from(sweeper.max_archive_steps),
        "one step per allowed step, and then it stopped"
    );
    assert_eq!(
        sweeper.memo.lock().await.len(),
        1,
        "and the agent keeps its tracking entry, since it was not archived"
    );
}

#[test]
#[timeout("1m")]
async fn a_stack_deeper_than_any_fixed_bound_still_drains_fully() {
    let layers = deep_layers(24);
    let environment_id = EnvironmentId::new();
    let agent_id = agent(1);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    stranded_ephemeral_oplog(&layers, &agent_id, environment_id).await;

    let sweeper = build(&layers, manual(), all_shards(), HashSet::new());

    sweeper.sweep_once(&CancellationToken::new()).await;
    let second = sweeper.sweep_once(&CancellationToken::new()).await;

    assert_eq!(second.route(EPHEMERAL_L1).count(Outcome::Archived), 1);
    assert_eq!(
        second.route(EPHEMERAL_L1).count(Outcome::ArchiveFailed),
        0,
        "a stack this deep is a supported configuration, not a miscounting layer"
    );

    // Every layer that can pass entries on has done so.
    for (level, archive) in layers.archives.iter().enumerate().rev().skip(1) {
        assert_eq!(
            archive
                .get_last_index(&owned_agent_id, AgentMode::Ephemeral)
                .await
                .unwrap(),
            OplogIndex::NONE,
            "layer {level} still holds entries for an agent reported as archived"
        );
    }

    assert_eq!(
        sweeper.max_archive_steps as usize,
        layers.archives.len() + ARCHIVE_STEP_SLACK,
        "the bound follows the stack it was built over"
    );
}

#[test]
async fn a_tick_stops_at_its_page_budget_when_pages_come_back_short() {
    let layers = layers();
    let environment_id = EnvironmentId::new();
    for i in 0..10 {
        stranded_ephemeral_oplog(&layers, &agent(100 + i as u128), environment_id).await;
    }

    // A budget of eight over pages of four allows two pages, and this backend answers one key
    // per ask, so only the page budget stops the tick.
    let sweeper = build_over(
        Arc::new(FixedPages {
            inner: layers.indexed_storage.clone(),
            keys_per_page: 1,
            duplicate_pages: false,
            cancel_on_scan: std::sync::Mutex::new(None),
            cancel_on_last_id: std::sync::Mutex::new(None),
            last_ids: std::sync::atomic::AtomicU64::new(0),
            calls: std::sync::atomic::AtomicU64::new(0),
        }),
        &layers,
        OplogSweepConfig {
            enabled: false,
            page_size: 4,
            max_scanned_per_tick: 8,
            ..OplogSweepConfig::default()
        },
        all_shards(),
        HashSet::new(),
    );

    let report = sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(report.scanned(), 2, "one key a page, and two pages allowed");
    assert!(report.route(EPHEMERAL_L1).truncated);
}

#[test]
async fn a_tick_stops_at_its_scan_budget_when_pages_come_back_long() {
    let layers = layers();
    let environment_id = EnvironmentId::new();
    for i in 0..10 {
        stranded_ephemeral_oplog(&layers, &agent(100 + i as u128), environment_id).await;
    }

    // Six pages of one fit the budget, but the backend answers four keys per ask, so the tick
    // has to count what it was handed.
    let sweeper = build_over(
        Arc::new(FixedPages {
            inner: layers.indexed_storage.clone(),
            keys_per_page: 4,
            duplicate_pages: false,
            cancel_on_scan: std::sync::Mutex::new(None),
            cancel_on_last_id: std::sync::Mutex::new(None),
            last_ids: std::sync::atomic::AtomicU64::new(0),
            calls: std::sync::atomic::AtomicU64::new(0),
        }),
        &layers,
        OplogSweepConfig {
            enabled: false,
            page_size: 1,
            max_scanned_per_tick: 6,
            ..OplogSweepConfig::default()
        },
        all_shards(),
        HashSet::new(),
    );

    let report = sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(
        report.scanned(),
        8,
        "two pages of four, the second one carrying past the budget"
    );
    assert!(report.route(EPHEMERAL_L1).truncated);
}

#[test]
#[timeout("1m")]
async fn a_tick_that_archives_resumes_where_it_left_off() {
    let layers = layers();
    let environment_id = EnvironmentId::new();
    let mut resident = HashSet::new();
    for i in 0..6 {
        let agent_id = agent(100 + i as u128);
        stranded_ephemeral_oplog(&layers, &agent_id, environment_id).await;
        // Two agents that can never be archived, left behind for a rewind to trip over.
        if i >= 4 {
            resident.insert(agent_id);
        }
    }

    // One page wide enough for the whole namespace, so which keys a page holds does not depend
    // on the storage's iteration order, and an archive budget low enough to stop the tick.
    let sweeper = build(
        &layers,
        OplogSweepConfig {
            enabled: false,
            page_size: 6,
            max_scanned_per_tick: 6,
            max_archives_per_tick: 1,
            ..OplogSweepConfig::default()
        },
        all_shards(),
        resident,
    );

    // Two ticks to finish the first pass and leave the four candidates quiet.
    sweeper.sweep_once(&CancellationToken::new()).await;
    sweeper.sweep_once(&CancellationToken::new()).await;

    let archiving = sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(archiving.scanned(), 6);
    assert_eq!(archiving.archived(), 4);
    assert!(archiving.route(EPHEMERAL_L1).truncated);

    // The tick stopped on its archive budget after walking the whole namespace, so the next one
    // resumes past the last key instead of rewinding onto the two it cannot archive.
    let next = sweeper.sweep_once(&CancellationToken::new()).await;
    assert_eq!(
        next.scanned(),
        0,
        "the tick restarted the namespace instead of resuming"
    );
}

#[test]
async fn a_sweep_without_a_shard_assignment_does_nothing() {
    let layers = layers();
    let environment_id = EnvironmentId::new();
    let agent_id = agent(1);
    stranded_ephemeral_oplog(&layers, &agent_id, environment_id).await;

    let sweeper = build(
        &layers,
        manual(),
        Arc::new(ShardServiceDefault::new()),
        HashSet::new(),
    );

    let report = sweeper.sweep_once(&CancellationToken::new()).await;
    assert!(report.unassigned);
    assert_eq!(report.scanned(), 0);
    assert_eq!(report.archived(), 0);
}

#[test]
async fn a_sweep_holding_a_zero_shard_assignment_does_nothing() {
    let layers = layers();
    let environment_id = EnvironmentId::new();
    let agent_id = agent(1);
    stranded_ephemeral_oplog(&layers, &agent_id, environment_id).await;

    // A registration can install shard ids with a shard count of zero, and routing an agent
    // through it would divide by zero.
    let shards = Arc::new(ShardServiceDefault::new());
    shards.register(
        0,
        &HashMap::from([(ShardId::new(0), ShardEpoch(0))]),
        None,
        revision_of(MANAGER, 0),
        NonZeroUsize::MIN,
    );
    let sweeper = build(&layers, manual(), shards, HashSet::new());

    let report = sweeper.sweep_once(&CancellationToken::new()).await;

    assert!(report.unassigned);
    assert_eq!(report.scanned(), 0);
    assert_eq!(report.archived(), 0);
}

#[test]
async fn a_sweep_holding_a_lapsed_lease_does_nothing() {
    let layers = layers();
    let environment_id = EnvironmentId::new();
    let agent_id = agent(1);
    stranded_ephemeral_oplog(&layers, &agent_id, environment_id).await;
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);

    // Expires as it is granted, so the lease has lapsed by the time a tick reads it.
    let shards = Arc::new(ShardServiceDefault::new());
    let wall_anchor = std::time::SystemTime::now();
    shards.register(
        1,
        &HashMap::from([(ShardId::new(0), ShardEpoch(0))]),
        Some(golem_common::model::ShardLeaseClock {
            sent_at: Instant::now(),
            wall_anchor,
            ttl: Duration::ZERO,
        }),
        revision_of(MANAGER, 0),
        NonZeroUsize::MIN,
    );
    let sweeper = build(&layers, manual(), shards, HashSet::new());

    // Two ticks, which is what a quiet agent takes to be archived under a live lease.
    for _ in 0..2 {
        let report = sweeper.sweep_once(&CancellationToken::new()).await;
        assert!(report.unassigned);
        assert_eq!(report.scanned(), 0);
    }
    assert_eq!(
        layers.archives[0]
            .get_last_index(&owned_agent_id, AgentMode::Ephemeral)
            .await
            .unwrap(),
        OplogIndex::from_u64(3),
        "the entries stay in the layer"
    );
}

#[test]
async fn a_disabled_sweep_never_ticks() {
    let layers = layers();
    let environment_id = EnvironmentId::new();
    let agent_id = agent(1);
    stranded_ephemeral_oplog(&layers, &agent_id, environment_id).await;
    let sweeper = build(
        &layers,
        OplogSweepConfig {
            enabled: false,
            interval: Duration::from_millis(1),
            ..OplogSweepConfig::default()
        },
        all_shards(),
        HashSet::new(),
    );

    tokio::time::timeout(
        Duration::from_millis(200),
        sweeper.clone().run(CancellationToken::new()),
    )
    .await
    .expect("a disabled sweep must return instead of ticking");
    assert_eq!(sweeper.memo.lock().await.len(), 0);
}

#[test]
async fn a_stack_with_no_source_layer_never_ticks() {
    let layers = layers();
    let sweeper = OplogSweeper::over_layers(
        OplogSweepConfig {
            enabled: true,
            interval: Duration::from_millis(1),
            ..OplogSweepConfig::default()
        },
        layers.indexed_storage.clone(),
        // Only the bottom layer, which can never be a source.
        &layers.archives[1..],
        all_shards(),
        Arc::new(DirectAccess {
            oplog_service: layers.oplog_service.clone(),
            refuse_archive: HashSet::new(),
            decline_archive: HashSet::new(),
            resident: resident_set(HashSet::new()),
        }),
    );

    assert!(sweeper.routes.is_empty());
    tokio::time::timeout(
        Duration::from_millis(200),
        sweeper.run(CancellationToken::new()),
    )
    .await
    .expect("a sweep with no route must return instead of ticking");
}

#[test]
async fn cancelling_the_token_stops_the_loop() {
    let layers = layers();
    let environment_id = EnvironmentId::new();
    let agent_id = agent(1);
    stranded_ephemeral_oplog(&layers, &agent_id, environment_id).await;
    let sweeper = build(
        &layers,
        OplogSweepConfig {
            enabled: true,
            interval: Duration::from_millis(5),
            ..OplogSweepConfig::default()
        },
        all_shards(),
        HashSet::new(),
    );

    let token = CancellationToken::new();
    let running = tokio::spawn({
        let sweeper = sweeper.clone();
        let token = token.clone();
        async move { sweeper.run(token).await }
    });

    // Wait for the work rather than the clock: a fixed sleep would assert how many ticks a
    // loaded machine managed.
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    for _ in 0..400 {
        if layers.archives[1]
            .get_last_index(&owned_agent_id, AgentMode::Ephemeral)
            .await
            .unwrap()
            != OplogIndex::NONE
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    token.cancel();

    tokio::time::timeout(Duration::from_secs(2), running)
        .await
        .expect("the loop must stop once the token is cancelled")
        .expect("the loop must not panic");

    assert_eq!(
        layers.archives[1]
            .get_last_index(&owned_agent_id, AgentMode::Ephemeral)
            .await
            .unwrap(),
        OplogIndex::from_u64(3),
        "the loop should have archived before it was asked to stop"
    );
}
