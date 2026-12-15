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

//! The compressed oplog archive through `OplogArchiveService`, on the in-memory, the filesystem
//! and the SQLite blob storage. Each backend runs in the process of the test.

use super::{BlobOplogArchiveService, incarnation_directory};
use crate::services::oplog::OplogArchiveService;
use crate::services::oplog::tests::TEST_FINGERPRINT;
use crate::storage::indexed::memory::InMemoryIndexedStorage;
use futures::StreamExt;
use golem_common::model::agent::AgentMode;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::{LogLevel, OplogEntry, OplogIndex};
use golem_common::model::{AgentId, OwnedAgentId, RetryConfig, ScanCursor};
use golem_service_base::db::sqlite::SqlitePool;
use golem_service_base::storage::blob::fs::FileSystemBlobStorage;
use golem_service_base::storage::blob::memory::InMemoryBlobStorage;
use golem_service_base::storage::blob::sqlite::SqliteBlobStorage;
use golem_service_base::storage::blob::{BlobStorage, BlobStorageNamespace};
use golem_service_support::config::DbSqliteConfig;
use pretty_assertions::assert_eq;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use test_r::test;

const MODE: AgentMode = AgentMode::Durable;

/// A blob archive at level 0 whose fences are in a new in-memory indexed storage. A storage
/// call runs once, without a retry.
fn blob_archive(storage: Arc<dyn BlobStorage + Send + Sync>) -> BlobOplogArchiveService {
    BlobOplogArchiveService::new(
        storage,
        Arc::new(InMemoryIndexedStorage::new()),
        0,
        RetryConfig {
            max_attempts: 1,
            min_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
            multiplier: 1.0,
            max_jitter_factor: None,
        },
    )
}

/// What the service tells about the archive of one agent: whether the archive exists, the entry
/// at the first index, and the last index.
type Observed = (bool, BTreeMap<OplogIndex, OplogEntry>, OplogIndex);

fn owned_agent_id(environment_id: EnvironmentId, h: u128) -> OwnedAgentId {
    OwnedAgentId::new(environment_id, &AgentId::from_parts(7, h))
}

fn log_entry(message: &str) -> OplogEntry {
    OplogEntry::log(
        None,
        None,
        LogLevel::Debug,
        "test".to_string(),
        message.to_string(),
        None,
    )
    .rounded()
}

/// Gives the agents of the test type that `scan_for_type` lists. The blob archive gives them in
/// one page.
async fn scan(
    service: &BlobOplogArchiveService,
    environment_id: EnvironmentId,
) -> BTreeSet<OwnedAgentId> {
    let page = service
        .scan_for_type(
            &environment_id,
            golem_common::model::type_id::TypeId::try_from(7u32).unwrap(),
            Some(MODE),
            ScanCursor::default(),
            100,
        )
        .await
        .unwrap();
    assert!(page.cursor.is_finished());
    page.agent_ids.into_iter().collect()
}

async fn observe(service: &BlobOplogArchiveService, agent: &OwnedAgentId) -> Observed {
    (
        service.exists(agent, MODE).await.unwrap(),
        service
            .read_source(agent, MODE, OplogIndex::INITIAL, 1)
            .await
            .unwrap(),
        service.get_last_index(agent, MODE).await.unwrap(),
    )
}

/// Each agent gets its own archive, which it can make, read, list and delete. The test deletes
/// one of them first and reads the others. Then it deletes the other four agents.
async fn check_that_each_agent_gets_its_own_archive(storage: Arc<dyn BlobStorage + Send + Sync>) {
    let service = blob_archive(storage);
    let environment_id = EnvironmentId::new();
    let archives: Box<[(OwnedAgentId, OplogEntry)]> = (1..=5)
        .map(|h| {
            (
                owned_agent_id(environment_id, h),
                log_entry(&format!("agent-{h}")),
            )
        })
        .collect();
    let observe_all = || {
        futures::stream::iter(archives.iter())
            .then(|(agent, _)| observe(&service, agent))
            .collect::<Vec<_>>()
    };
    let expected = |deleted: &[&OwnedAgentId]| {
        (
            archives
                .iter()
                .map(|(agent, entry)| {
                    if deleted.contains(&agent) {
                        (false, BTreeMap::new(), OplogIndex::NONE)
                    } else {
                        (
                            true,
                            BTreeMap::from([(OplogIndex::INITIAL, entry.clone())]),
                            OplogIndex::INITIAL,
                        )
                    }
                })
                .collect::<Vec<Observed>>(),
            archives
                .iter()
                .map(|(agent, _)| agent)
                .filter(|agent| !deleted.contains(agent))
                .cloned()
                .collect::<BTreeSet<_>>(),
        )
    };

    futures::stream::iter(archives.iter())
        .for_each(|(agent, entry)| {
            let service = &service;
            async move {
                service
                    .open(agent, MODE, TEST_FINGERPRINT, None)
                    .await
                    .unwrap()
                    .append(&[(OplogIndex::INITIAL, entry.clone())])
                    .await
                    .unwrap();
            }
        })
        .await;
    let made = (observe_all().await, scan(&service, environment_id).await);

    let first_deleted = &archives[3].0;
    service
        .delete(
            first_deleted,
            MODE,
            crate::services::oplog::ArchiveIncarnations::Only(TEST_FINGERPRINT),
            None,
        )
        .await
        .unwrap();
    let after_one_delete = (observe_all().await, scan(&service, environment_id).await);

    futures::stream::iter(archives.iter())
        .filter(|(agent, _)| futures::future::ready(agent != first_deleted))
        .for_each(|(agent, _)| {
            let service = &service;
            async move {
                service
                    .delete(
                        agent,
                        MODE,
                        crate::services::oplog::ArchiveIncarnations::Only(TEST_FINGERPRINT),
                        None,
                    )
                    .await
                    .unwrap()
            }
        })
        .await;
    let after_all_deletes = (observe_all().await, scan(&service, environment_id).await);

    let all_agents = archives
        .iter()
        .map(|(agent, _)| agent)
        .collect::<Box<[_]>>();
    assert_eq!(
        (made, after_one_delete, after_all_deletes),
        (
            expected(&[]),
            expected(&[first_deleted]),
            expected(&all_agents)
        )
    );
}

#[test]
async fn each_agent_gets_its_own_archive_on_the_in_memory_backend() {
    check_that_each_agent_gets_its_own_archive(Arc::new(InMemoryBlobStorage::new())).await;
}

#[test]
async fn each_agent_gets_its_own_archive_on_the_filesystem_backend() {
    let root = TempDir::new().unwrap();
    check_that_each_agent_gets_its_own_archive(Arc::new(
        FileSystemBlobStorage::new(root.path()).await.unwrap(),
    ))
    .await;
}

#[test]
async fn each_agent_gets_its_own_archive_on_the_sqlite_backend() {
    let root = TempDir::new().unwrap();
    let pool = SqlitePool::configured(&DbSqliteConfig {
        database: root
            .path()
            .join("blob_storage.db")
            .to_string_lossy()
            .into_owned(),
        max_connections: 4,
        foreign_keys: false,
    })
    .await
    .unwrap();
    check_that_each_agent_gets_its_own_archive(Arc::new(
        SqliteBlobStorage::new(pool).await.unwrap(),
    ))
    .await;
}

/// `drop_prefix` deletes the last chunk of the archive that it empties. The next append on the
/// same archive publishes a chunk again. So the archive exists, and the scan lists the agent
/// again.
#[test]
async fn an_archive_that_drop_prefix_empties_comes_back_on_the_next_append() {
    let service = blob_archive(Arc::new(InMemoryBlobStorage::new()));
    let environment_id = EnvironmentId::new();
    let agent = owned_agent_id(environment_id, 1);
    let second = log_entry("second");
    let archive = service
        .open(&agent, MODE, TEST_FINGERPRINT, None)
        .await
        .unwrap();

    archive
        .append(&[(OplogIndex::INITIAL, log_entry("first"))])
        .await
        .unwrap();
    let dropped = archive.drop_prefix(OplogIndex::INITIAL).await.unwrap();
    let emptied = (
        dropped,
        service.exists(&agent, MODE).await.unwrap(),
        scan(&service, environment_id).await,
    );
    archive
        .append(&[(OplogIndex::INITIAL.next(), second.clone())])
        .await
        .unwrap();
    let appended = (
        service.exists(&agent, MODE).await.unwrap(),
        scan(&service, environment_id).await,
        service
            .read_source(&agent, MODE, OplogIndex::INITIAL.next(), 1)
            .await
            .unwrap(),
    );

    assert_eq!(
        (emptied, appended),
        (
            (1, false, BTreeSet::new()),
            (
                true,
                BTreeSet::from([agent]),
                BTreeMap::from([(OplogIndex::INITIAL.next(), second)])
            )
        )
    );
}

/// A process that stops after it reserves the key of a chunk and before the chunk lands leaves a
/// zero-byte reservation in the directory of the archive. The test makes such a reservation and
/// an object whose name is not a chunk key. The directory holds no archive: `exists` gives false,
/// and the scan skips the agent. The next append publishes its own chunk.
#[test]
async fn a_directory_without_a_published_chunk_holds_no_archive() {
    let storage = Arc::new(InMemoryBlobStorage::new());
    let service = blob_archive(storage.clone());
    let environment_id = EnvironmentId::new();
    let agent = owned_agent_id(environment_id, 1);
    let entry = log_entry("entry");

    for (name, bytes) in [
        ("0-unlisted".to_string(), &b"not-an-oplog-chunk"[..]),
        (format!("chunk-1-1-{}", uuid::Uuid::new_v4()), &b""[..]),
    ] {
        storage
            .put_raw(
                "test",
                "test",
                BlobStorageNamespace::CompressedOplog {
                    environment_id,
                    type_tag: agent.agent_id.type_tag(),
                    agent_mode: MODE,
                    level: 0,
                },
                &Path::new(&incarnation_directory(&agent.agent_id, TEST_FINGERPRINT)).join(name),
                bytes,
            )
            .await
            .unwrap();
    }
    let before = (
        service.exists(&agent, MODE).await.unwrap(),
        scan(&service, environment_id).await,
    );
    service
        .open(&agent, MODE, TEST_FINGERPRINT, None)
        .await
        .unwrap()
        .append(&[(OplogIndex::INITIAL, entry.clone())])
        .await
        .unwrap();
    let after = (
        service.exists(&agent, MODE).await.unwrap(),
        scan(&service, environment_id).await,
        service
            .read_source(&agent, MODE, OplogIndex::INITIAL, 1)
            .await
            .unwrap(),
    );

    assert_eq!(
        (before, after),
        (
            (false, BTreeSet::new()),
            (
                true,
                BTreeSet::from([agent]),
                BTreeMap::from([(OplogIndex::INITIAL, entry)])
            )
        )
    );
}

/// A scan charges the keys that it listed, not the agents that it found: an agent with three
/// chunks costs three keys. Over all pages, the scan charges each object of the level once.
#[test]
async fn a_scan_charges_every_listed_chunk_of_an_agent() {
    let storage: Arc<dyn BlobStorage + Send + Sync> = Arc::new(InMemoryBlobStorage::new());
    let service = blob_archive(storage.clone());
    let environment_id = EnvironmentId::new();
    let agents = (1..=4)
        .map(|h| owned_agent_id(environment_id, h))
        .collect::<BTreeSet<_>>();
    for agent in &agents {
        let archive = service
            .open(agent, MODE, TEST_FINGERPRINT, None)
            .await
            .unwrap();
        for index in 1..=3 {
            archive
                .append(&[(
                    OplogIndex::from_u64(index),
                    log_entry(&format!("entry-{index}")),
                )])
                .await
                .unwrap();
        }
    }
    let listed_objects = storage
        .list_blobs_below(
            "test",
            "count",
            BlobStorageNamespace::CompressedOplog {
                environment_id,
                type_tag: 7,
                agent_mode: MODE,
                level: 0,
            },
            Path::new(""),
        )
        .await
        .unwrap()
        .len() as u64;
    assert_eq!(listed_objects, 12, "each agent holds three chunks");

    let mut cursor = ScanCursor::default();
    let mut pages = Vec::new();
    loop {
        let page = service
            .scan_for_type(
                &environment_id,
                golem_common::model::type_id::TypeId::try_from(7u32).unwrap(),
                Some(MODE),
                cursor,
                6,
            )
            .await
            .unwrap();
        pages.push((page.agent_ids, page.examined_keys));
        if page.cursor.is_finished() {
            break;
        }
        cursor = page.cursor;
    }

    let first_page = (pages[0].0.len(), pages[0].1);
    let found = pages
        .iter()
        .flat_map(|(agents, _)| agents.iter().cloned())
        .collect::<BTreeSet<_>>();
    let charged = pages.iter().map(|(_, examined)| examined).sum::<u64>();
    assert_eq!(
        (first_page, found, charged),
        ((2, 6), agents, listed_objects)
    );
}

/// A release whose handle has no retention record removes the record of the blob level. A record
/// that an earlier incarnation left there, such as after a delete that stopped, would otherwise
/// be read as the retention of the agent.
#[test]
async fn a_release_without_a_retention_record_removes_a_stale_one() {
    use crate::services::oplog::retention::OplogRetention;
    use golem_common::model::ShardEpoch;
    use golem_common::model::component::ComponentRevision;

    let service = blob_archive(Arc::new(InMemoryBlobStorage::new()));
    let agent = owned_agent_id(EnvironmentId::new(), 1);
    let archive = service
        .open(&agent, MODE, TEST_FINGERPRINT, Some(ShardEpoch(1)))
        .await
        .unwrap();
    archive
        .append(&[(OplogIndex::INITIAL, log_entry("create"))])
        .await
        .unwrap();
    let stale =
        OplogRetention::at_boundary(OplogIndex::from_u64(5), ComponentRevision::new(1).unwrap());

    assert!(archive.keep_released_retention(Some(stale)).await.unwrap());
    let kept = service.released_retention(&agent, MODE).await.unwrap();
    assert!(archive.keep_released_retention(None).await.unwrap());
    let after = service.released_retention(&agent, MODE).await.unwrap();

    assert_eq!((kept, after), (Some(stale), None));
}
