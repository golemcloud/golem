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
use crate::services::golem_config::FilesystemStorageMode;
use std::time::Duration;
use test_r::test;

struct ReadProducerFixture {
    _root: tempfile::TempDir,
    filesystem: agent_filesystem::ResidentFilesystem,
    window: crate::services::resource_usage_metering::ResourceUsageMeteringWindow,
    generation_handle: FilesystemGenerationHandle,
    descriptor: AgentDescriptor,
}

impl ReadProducerFixture {
    async fn new(contents: Bytes) -> Self {
        use crate::filesystem::sandbox::SandboxFilesystemProvisioning;
        use crate::services::active_agents::{ConcurrentAgentsScheduler, MemoryGrant};
        use crate::services::agent_filesystem::{
            ResolvedStorageLimits, bind_resource_usage_metering, create_fresh,
            finish_reconstruction, finish_replay, materialize_baseline, no_initial_files,
            open_resource_usage_window, reconstruction_generation_handle,
            resident_generation_handle, scratch_directory,
        };
        use crate::services::golem_config::FilesystemStorageConfig;
        use crate::services::linear_memory::LinearMemoryTracker;
        use crate::services::resource_limits::AtomicResourceEntry;
        use crate::services::resource_usage_metering::ResourceUsageAccount;
        use golem_common::model::OwnedAgentId;
        use golem_common::model::account::AccountId;
        use golem_common::model::agent::AgentMode;
        use golem_common::model::environment::EnvironmentId;
        use std::sync::Arc;
        use std::time::Instant;
        use uuid::Uuid;

        let root = tempfile::tempdir().unwrap();
        let profile = FilesystemStorageConfig {
            mode: FilesystemStorageMode::Directory {
                root: root.path().into(),
            },
            ..FilesystemStorageConfig::default()
        };
        let agent = OwnedAgentId::new(EnvironmentId::new(), &crate::test_agent_id("p3-pull-read"));
        let provisioning =
            SandboxFilesystemProvisioning::new(&profile.mode, profile.cleanup_retry.clone())
                .unwrap();
        let created = create_fresh(
            provisioning,
            scratch_directory().await,
            agent.clone(),
            ResolvedStorageLimits::Unlimited,
        )
        .await
        .unwrap();
        let entry = Arc::new(AtomicResourceEntry::new(0, 0, 0, 0, 1));
        let memory = LinearMemoryTracker::new(
            0,
            0,
            AgentMode::Durable,
            false,
            false,
            entry.clone(),
            Arc::new(std::sync::Mutex::new(MemoryGrant::inert(0))),
            Instant::now(),
        );
        let reconstructing = bind_resource_usage_metering(
            created,
            ResourceUsageAccount::new(AgentMode::Durable, memory, entry.clone()),
        )
        .unwrap();
        let scheduler = Arc::new(ConcurrentAgentsScheduler::new());
        let account_id = AccountId(Uuid::new_v4());
        scheduler.register_account(account_id, entry).await;
        let permit = scheduler.acquire(account_id, agent.agent_id).await;
        let window = open_resource_usage_window(&reconstructing, permit)
            .await
            .unwrap();
        let reconstructing = materialize_baseline(
            reconstructing,
            no_initial_files().await,
            None::<std::convert::Infallible>,
        )
        .await
        .unwrap();
        let generation_handle = reconstruction_generation_handle(&reconstructing).unwrap();
        let opened = route_open(
            &generation_handle,
            PathTarget::at_root(&generation_handle, "large-file").unwrap(),
            types::PathFlags::SYMLINK_FOLLOW,
            types::OpenFlags::CREATE | types::OpenFlags::TRUNCATE,
            types::DescriptorFlags::READ | types::DescriptorFlags::WRITE,
            Box::pin(std::future::pending()),
        )
        .await
        .unwrap();
        let OpenNode::File(file) = &opened.node else {
            panic!("sandbox file open returned a directory")
        };
        let (written, _) = route_stream_chunk(
            &generation_handle,
            file,
            WritePlacement::At(0),
            contents.clone(),
        )
        .unwrap()
        .await
        .unwrap()
        .unwrap();
        assert_eq!(written, contents.len());
        let descriptor = AgentDescriptor::new(opened.node, PathBuf::from("large-file"));
        let reconstructing = finish_replay(reconstructing).await.unwrap();
        let filesystem = finish_reconstruction(reconstructing).await.unwrap();
        let generation_handle = resident_generation_handle(&filesystem);

        Self {
            _root: root,
            filesystem,
            window,
            generation_handle,
            descriptor,
        }
    }

    async fn close(self) {
        use crate::services::agent_filesystem::{delete, seal};
        use crate::services::resource_usage_metering::close_window;
        use std::time::Instant;

        drop(self.descriptor);
        close_window(self.window, Instant::now() + Duration::from_secs(1))
            .await
            .unwrap();
        delete(seal(self.filesystem)).await.unwrap();
    }
}

fn no_interrupt() -> FilesystemInterruptSignal {
    Box::pin(std::future::pending())
}

#[test]
async fn a_file_read_cursor_reads_one_bounded_chunk_and_moves_only_when_advanced() {
    let contents = Bytes::from(
        (0..FILESYSTEM_READ_CHUNK_SIZE * 3 + 123)
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>(),
    );
    let fixture = ReadProducerFixture::new(contents.clone()).await;
    let mut cursor = FileReadCursor::new(fixture.descriptor.clone(), 17);
    let handle = &fixture.generation_handle;

    let first = cursor
        .read(handle, FILESYSTEM_READ_CHUNK_SIZE, no_interrupt())
        .unwrap()
        .await
        .unwrap();
    assert_eq!(first, contents.slice(17..17 + FILESYSTEM_READ_CHUNK_SIZE));
    // A read that the guest did not get leaves the cursor in place.
    let again = cursor
        .read(handle, FILESYSTEM_READ_CHUNK_SIZE, no_interrupt())
        .unwrap()
        .await
        .unwrap();
    assert_eq!(again, first);

    cursor.advance(first.len()).unwrap();
    let second = cursor
        .read(handle, 4096, no_interrupt())
        .unwrap()
        .await
        .unwrap();
    assert_eq!(
        second,
        contents.slice(17 + FILESYSTEM_READ_CHUNK_SIZE..17 + FILESYSTEM_READ_CHUNK_SIZE + 4096)
    );

    cursor
        .advance(contents.len() - 17 - FILESYSTEM_READ_CHUNK_SIZE)
        .unwrap();
    assert!(
        cursor
            .read(handle, FILESYSTEM_READ_CHUNK_SIZE, no_interrupt())
            .unwrap()
            .await
            .unwrap()
            .is_empty()
    );
    drop(cursor);
    fixture.close().await;
}

#[test]
async fn a_file_read_cursor_reports_an_offset_overflow() {
    let fixture = ReadProducerFixture::new(Bytes::new()).await;
    let mut cursor = FileReadCursor::new(fixture.descriptor.clone(), u64::MAX - 1);
    assert!(matches!(
        cursor.advance(2).unwrap_err().downcast(),
        Ok(types::ErrorCode::Overflow)
    ));
    drop(cursor);
    fixture.close().await;
}

#[test]
async fn the_read_producer_hands_out_its_first_chunk_before_it_demands_more() {
    let first = Bytes::from(vec![0x5a; 10]);
    let (demands_tx, mut demands_rx) = tokio::sync::mpsc::channel(1);
    let mut producer = FilesystemReadProducer::new(first.clone(), demands_tx);

    assert_eq!(producer.take_buffered(4), first.slice(..4));
    assert_eq!(producer.take_buffered(usize::MAX), first.slice(4..));
    assert!(demands_rx.try_recv().is_err());

    let mut cx = Context::from_waker(std::task::Waker::noop());
    assert!(producer.poll_reply(&mut cx, 7).is_pending());
    let demand = demands_rx.try_recv().unwrap();
    assert_eq!(demand.length, 7);
    // At most one demand is in flight.
    assert!(producer.poll_reply(&mut cx, 7).is_pending());
    assert!(demands_rx.try_recv().is_err());

    let _ = demand
        .reply
        .send(ReadReply::Data(Bytes::from_static(b"abc")));
    assert!(matches!(
        producer.poll_reply(&mut cx, 7),
        Poll::Ready(Ok(ReadReply::Data(bytes))) if bytes == Bytes::from_static(b"abc")
    ));
    assert!(!producer.has_pending());
}

#[test]
async fn a_cancelled_native_read_retains_its_bytes_for_a_smaller_read() {
    let (demands_tx, mut demands_rx) = tokio::sync::mpsc::channel(1);
    let mut producer = FilesystemReadProducer::new(Bytes::new(), demands_tx);
    {
        let read = producer.read_native(9);
        tokio::pin!(read);
        assert!(futures::poll!(&mut read).is_pending());
    }
    let demand = demands_rx.try_recv().unwrap();
    assert_eq!(demand.length, 9);
    assert!(
        demand
            .reply
            .send(ReadReply::Data(Bytes::from_static(b"abcdefghi")))
            .is_ok()
    );
    assert_eq!(producer.read_native(2).await.unwrap(), "ab");
    assert_eq!(producer.read_native(20).await.unwrap(), "cdefghi");
    assert!(demands_rx.try_recv().is_err());
}
