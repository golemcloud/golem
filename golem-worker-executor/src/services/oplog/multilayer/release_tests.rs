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

//! The release of the oplog rows of a fully archived agent at the drop of its handle.

use super::*;
use crate::services::oplog::blob::BlobOplogArchiveService;
use crate::services::oplog::compressed::CompressedOplogArchiveService;
use crate::services::oplog::primary::PrimaryOplogService;
use crate::services::oplog::retention::test_oplog::{
    RetainedOplog, dated_entry, execution_status, expired, idx, last_known_status,
};
use crate::services::oplog::retention::{
    RetentionOplogService, read_stored_oplog_retention, restore_oplog_retention,
};
use crate::storage::indexed::memory::InMemoryIndexedStorage;
use crate::storage::keyvalue::memory::InMemoryKeyValueStorage;
use golem_common::model::RetryConfig;
use golem_common::model::component::ComponentRevision;
use golem_service_base::storage::blob::memory::InMemoryBlobStorage;
use nonempty_collections::nev;
use test_r::test;

/// The stack of an executor: retention over a multi-layer oplog with a primary oplog, a
/// compressed level and a blob level at the bottom.
struct Executor {
    fixture: RetainedOplog,
    indexed: Arc<InMemoryIndexedStorage>,
    kv: Arc<InMemoryKeyValueStorage>,
}

impl Executor {
    async fn new() -> Self {
        Self::on(
            Arc::new(InMemoryIndexedStorage::new()),
            Arc::new(InMemoryBlobStorage::new()),
            Arc::new(InMemoryKeyValueStorage::new()),
        )
        .await
    }

    async fn on(
        indexed: Arc<InMemoryIndexedStorage>,
        blob: Arc<InMemoryBlobStorage>,
        kv: Arc<InMemoryKeyValueStorage>,
    ) -> Self {
        let primary: Arc<dyn OplogService> = Arc::new(
            PrimaryOplogService::new(
                indexed.clone(),
                blob.clone(),
                100,
                100,
                4096,
                32,
                RetryConfig::default(),
            )
            .await,
        );
        let compressed: Arc<dyn OplogArchiveService> = Arc::new(
            CompressedOplogArchiveService::new(indexed.clone(), 1, RetryConfig::default()),
        );
        let bottom: Arc<dyn OplogArchiveService> = Arc::new(BlobOplogArchiveService::new(
            blob,
            indexed.clone(),
            2,
            RetryConfig::default(),
        ));
        let multilayer = MultiLayerOplogService::new(primary, nev![compressed, bottom], 100, 100)
            .with_retention_storage(kv.clone());
        let service = Arc::new(RetentionOplogService::new(Arc::new(multilayer), kv.clone()));
        Self {
            fixture: RetainedOplog::over(service, kv.clone()),
            indexed,
            kv,
        }
    }

    /// Another executor on the same storage, for the same agent.
    async fn sharing_storage_with(other: &Executor, blob: Arc<InMemoryBlobStorage>) -> Self {
        let mut executor = Self::on(other.indexed.clone(), blob, other.kv.clone()).await;
        executor.fixture.owned_agent_id = other.fixture.owned_agent_id.clone();
        executor.fixture.component_id = other.fixture.component_id;
        executor
    }

    fn owner(&self) -> &OwnedAgentId {
        &self.fixture.owned_agent_id
    }

    async fn create(&self, epoch: u64) -> Arc<dyn Oplog> {
        self.fixture
            .create(self.fixture.create_entry(), ShardEpoch(epoch))
            .await
    }

    async fn open(&self, epoch: u64) -> Arc<dyn Oplog> {
        let service = &self.fixture.service;
        service
            .open(
                &mut service.lock_lifecycle(&self.owner().agent_id).await,
                self.owner(),
                AgentMode::Durable,
                None,
                self.fixture.metadata(),
                last_known_status(),
                execution_status(),
                Some(ShardEpoch(epoch)),
            )
            .await
            .unwrap()
    }

    async fn rows(&self) -> Vec<String> {
        self.indexed.stored_keys().await
    }

    async fn stored_retention(&self) -> Option<OplogRetention> {
        read_stored_oplog_retention(
            self.kv.as_ref(),
            self.owner(),
            AgentMode::Durable,
            self.fixture.fingerprint,
        )
        .await
        .unwrap()
    }

    async fn store_retention(&self, retention: OplogRetention) {
        assert!(
            restore_oplog_retention(
                self.kv.as_ref(),
                self.owner(),
                AgentMode::Durable,
                self.fixture.fingerprint,
                retention
            )
            .await
            .unwrap()
        );
    }

    async fn retention(&self) -> OplogRetention {
        self.fixture
            .service
            .retention(self.owner(), AgentMode::Durable)
            .await
            .unwrap()
    }
}

/// Adds the entries `from..=to` and commits them.
async fn write(oplog: &Arc<dyn Oplog>, from: u64, to: u64) {
    for index in from..=to {
        oplog.add(dated_entry(index)).await.unwrap();
    }
    oplog.commit(CommitLevel::Always).await.unwrap();
}

/// Moves every entry into the bottom archive.
async fn archive_fully(oplog: &Arc<dyn Oplog>) {
    while MultiLayerOplog::try_archive_blocking(oplog)
        .await
        .unwrap()
        .expect("a multi-layer oplog")
    {}
}

/// Drops the last handle and waits until it closed, with the release it ran.
async fn close(oplog: Arc<dyn Oplog>) {
    let closed = oplog.closed();
    drop(oplog);
    closed.await.unwrap();
}

fn retention_at(start: u64) -> OplogRetention {
    OplogRetention::at_boundary(idx(start), ComponentRevision::new(3).unwrap())
}

#[test]
async fn the_drop_of_a_fully_archived_handle_releases_every_row() {
    let executor = Executor::new().await;
    let oplog = executor.create(1).await;
    write(&oplog, 2, 10).await;
    archive_fully(&oplog).await;
    assert!(!executor.rows().await.is_empty());

    close(oplog).await;

    assert_eq!(executor.rows().await, Vec::<String>::new());
    assert_eq!(executor.stored_retention().await, None);
    let entries = executor.fixture.read(1, 10).await.unwrap();
    assert_eq!(
        entries.keys().copied().collect::<Vec<_>>(),
        (1..=10).map(idx).collect::<Vec<_>>()
    );
    assert_eq!(entries[&idx(7)], dated_entry(7));
    assert_eq!(executor.retention().await, OplogRetention::FULL);
    // A cold read writes no row.
    assert_eq!(executor.rows().await, Vec::<String>::new());

    let reopened = executor.open(1).await;
    write(&reopened, 11, 12).await;
    close(reopened).await;
    assert!(!executor.rows().await.is_empty());
    assert_eq!(executor.fixture.read(1, 12).await.unwrap().len(), 12);
}

#[test]
async fn the_release_moves_the_retention_record_and_a_writable_open_restores_it() {
    let executor = Executor::new().await;
    let oplog = executor.create(1).await;
    write(&oplog, 2, 10).await;
    executor.store_retention(retention_at(4)).await;
    archive_fully(&oplog).await;

    close(oplog).await;

    assert_eq!(executor.rows().await, Vec::<String>::new());
    assert_eq!(executor.stored_retention().await, None);
    assert_eq!(executor.retention().await, retention_at(4));
    assert_eq!(executor.fixture.read(2, 3).await, Err(expired(4)));
    assert_eq!(executor.fixture.read(4, 7).await.unwrap().len(), 7);
    assert_eq!(executor.rows().await, Vec::<String>::new());
    assert_eq!(executor.stored_retention().await, None);

    let reopened = executor.open(1).await;
    assert_eq!(reopened.retention(), retention_at(4));
    assert_eq!(executor.stored_retention().await, Some(retention_at(4)));
    write(&reopened, 11, 11).await;
    close(reopened).await;
    assert_eq!(executor.stored_retention().await, Some(retention_at(4)));
    assert_eq!(executor.fixture.read(4, 8).await.unwrap().len(), 8);

    // A second release keeps the same retention.
    let reopened = executor.open(1).await;
    archive_fully(&reopened).await;
    close(reopened).await;
    assert_eq!(executor.rows().await, Vec::<String>::new());
    assert_eq!(executor.stored_retention().await, None);
    assert_eq!(executor.retention().await, retention_at(4));
}

#[test]
async fn no_release_while_the_primary_oplog_holds_entries() {
    let executor = Executor::new().await;
    let oplog = executor.create(1).await;
    write(&oplog, 2, 5).await;
    executor.store_retention(retention_at(3)).await;

    close(oplog).await;

    let rows = executor.rows().await;
    assert!(
        rows.iter().any(|row| row.contains("/oplog/")),
        "the primary oplog rows stay: {rows:?}"
    );
    assert_eq!(executor.stored_retention().await, Some(retention_at(3)));
    assert_eq!(executor.fixture.read(3, 3).await.unwrap().len(), 3);
}

#[test]
async fn a_newer_owner_refuses_the_release_and_the_retention_record_stays() {
    let blob = Arc::new(InMemoryBlobStorage::new());
    let older = Executor::on(
        Arc::new(InMemoryIndexedStorage::new()),
        blob.clone(),
        Arc::new(InMemoryKeyValueStorage::new()),
    )
    .await;
    let oplog = older.create(1).await;
    write(&oplog, 2, 10).await;
    older.store_retention(retention_at(4)).await;
    archive_fully(&oplog).await;

    let newer = Executor::sharing_storage_with(&older, blob).await;
    let taken_over = newer.open(2).await;

    close(oplog).await;

    assert_eq!(newer.stored_retention().await, Some(retention_at(4)));
    let rows = newer.rows().await;
    assert!(
        rows.iter()
            .any(|row| row.contains("/oplog/") && row.ends_with("@ 2")),
        "the newer owner's primary record stays: {rows:?}"
    );
    write(&taken_over, 11, 12).await;
    assert_eq!(taken_over.retention(), retention_at(4));
    close(taken_over).await;
    assert_eq!(newer.fixture.read(4, 9).await.unwrap().len(), 9);
}

#[test]
async fn the_delete_of_the_agent_while_its_handle_lives_leaves_nothing_to_release() {
    let executor = Executor::new().await;
    let oplog = executor.create(1).await;
    write(&oplog, 2, 10).await;
    executor.store_retention(retention_at(4)).await;
    archive_fully(&oplog).await;

    executor.fixture.delete(Some(ShardEpoch(1))).await.unwrap();
    close(oplog).await;

    assert_eq!(executor.rows().await, Vec::<String>::new());
    assert_eq!(executor.stored_retention().await, None);
    assert_eq!(executor.retention().await, OplogRetention::FULL);
    assert_eq!(
        executor
            .fixture
            .service
            .get_last_index(executor.owner(), AgentMode::Durable)
            .await
            .unwrap(),
        OplogIndex::NONE
    );
}

#[test]
async fn an_open_right_after_the_drop_waits_for_the_release() {
    let executor = Executor::new().await;
    let oplog = executor.create(1).await;
    write(&oplog, 2, 10).await;
    executor.store_retention(retention_at(4)).await;
    archive_fully(&oplog).await;

    drop(oplog);
    let reopened = executor.open(1).await;
    assert_eq!(reopened.retention(), retention_at(4));
    assert_eq!(
        executor.stored_retention().await,
        Some(retention_at(4)),
        "the reopened agent keeps its retention record in the key-value storage"
    );
    write(&reopened, 11, 11).await;
    close(reopened).await;

    assert_eq!(executor.retention().await, retention_at(4));
    assert_eq!(executor.fixture.read(4, 8).await.unwrap().len(), 8);
    let rows = executor.rows().await;
    assert!(
        rows.iter().any(|row| row.contains("/oplog/")),
        "the primary oplog rows of the reopened agent stay: {rows:?}"
    );
}

#[test]
async fn a_replaced_handle_leaves_the_rows_of_the_newer_handle_alone() {
    let executor = Executor::new().await;
    let created = executor.create(1).await;
    write(&created, 2, 10).await;
    close(created).await;
    executor.store_retention(retention_at(4)).await;
    let older = executor.open(1).await;
    let newer = executor.open(2).await;
    archive_fully(&newer).await;
    close(newer).await;
    assert_eq!(executor.rows().await, Vec::<String>::new());

    close(older).await;

    assert_eq!(
        executor.rows().await,
        Vec::<String>::new(),
        "the replaced handle writes no row back"
    );
    assert_eq!(executor.stored_retention().await, None);
    assert_eq!(executor.retention().await, retention_at(4));
    assert_eq!(executor.fixture.read(4, 7).await.unwrap().len(), 7);
}

#[test]
async fn a_handle_of_an_agent_that_another_executor_deleted_writes_no_row() {
    let blob = Arc::new(InMemoryBlobStorage::new());
    let older = Executor::on(
        Arc::new(InMemoryIndexedStorage::new()),
        blob.clone(),
        Arc::new(InMemoryKeyValueStorage::new()),
    )
    .await;
    let oplog = older.create(1).await;
    write(&oplog, 2, 10).await;
    archive_fully(&oplog).await;
    let newer = Executor::sharing_storage_with(&older, blob).await;
    close(newer.open(2).await).await;
    newer.fixture.delete(Some(ShardEpoch(2))).await.unwrap();
    assert_eq!(newer.rows().await, Vec::<String>::new());

    close(oplog).await;

    assert_eq!(
        older.rows().await,
        Vec::<String>::new(),
        "the deleted agent keeps no row"
    );
}
