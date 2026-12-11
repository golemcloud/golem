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

//! An oplog read must not return the entries of another incarnation when the agent is deleted
//! and created again under the same ID after the worker service compared the fingerprint and
//! before the executor read the oplog. The worker service sends the fingerprint of the
//! incarnation that it authorized, and the executor fails the read as not found when it holds
//! another incarnation.
//!
//! The barrier is the audit record of the allowed `ReadAgentOplog` decision. In production the
//! worker service writes it to the registry over gRPC (`GrpcRegistryService::record`), after the
//! fingerprint check in `read_agent_with_access` and before `WorkerClient::get_oplog`. The fake
//! executor (`RecordingWorkerClient`) serves each read from the incarnation it holds when the read
//! arrives, as the real executor does with `resolve_agent_identity`, writes that incarnation's
//! fingerprint into the entry it returns, and refuses a read that names another fingerprint, as
//! the real executor does.

use super::*;
use golem_common::model::oplog::{PublicOplogEntry, PublicOplogPageEntry};
use golem_service_base::model::auth::audit::{
    AuditRecord, AuditSink, AuditSinkError, DecisionAudit,
};
use test_r::test;
use tokio::sync::Semaphore;

const BARRIER_TIMEOUT: Duration = Duration::from_secs(10);

/// Parks the first audit record it receives until the test releases it.
struct ParkingAuditSink {
    armed: std::sync::atomic::AtomicBool,
    parked: Semaphore,
    release: Semaphore,
}

impl ParkingAuditSink {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            armed: std::sync::atomic::AtomicBool::new(true),
            parked: Semaphore::new(0),
            release: Semaphore::new(0),
        })
    }
}

#[async_trait]
impl AuditSink for ParkingAuditSink {
    async fn record(&self, _record: AuditRecord) -> Result<(), AuditSinkError> {
        if self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.parked.add_permits(1);
            self.release.acquire().await.unwrap().forget();
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
enum Read {
    Page,
    Range,
    Entry,
    Search,
}

/// When the agent gets a new incarnation under the same ID.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Recreation {
    Never,
    BeforeTheRead,
    WhileTheAuditRecordIsWritten,
}

struct Outcome {
    expected: AgentFingerprint,
    recreated: AgentFingerprint,
    result: Result<Vec<String>, WorkerServiceError>,
}

/// Reads the oplog of the harness's keyed agent with the fingerprint of its first incarnation.
async fn read_with_recreation(read: Read, recreation: Recreation) -> Outcome {
    let mut harness = RestHarness::new(AgentMode::Durable);
    harness
        .worker_client
        .set_metadata_component_revision(harness.component_revision);
    let sink = ParkingAuditSink::new();
    harness.worker_service.audit = DecisionAudit::new(sink.clone(), Duration::from_secs(5));
    let agent_id = harness.keyed_agent_id();
    let owned = harness.owned(&agent_id);
    let auth = auth_ctx_with_permissions(vec![oplog_target(&agent_id, OplogResourcePattern::Any)]);
    let expected = harness.worker_client.fingerprint;

    // The new incarnation: same agent ID (keyed agents derive it from the key), new fingerprint.
    let recreated = AgentFingerprint::new();
    let recreate = || {
        *harness.worker_client.recreated_fingerprint.lock().unwrap() = Some(recreated);
    };

    if recreation == Recreation::BeforeTheRead {
        recreate();
    }
    if recreation != Recreation::WhileTheAuditRecordIsWritten {
        sink.armed.store(false, std::sync::atomic::Ordering::SeqCst);
    }

    let service = &harness.worker_service;
    let reading = async {
        let entries = match read {
            Read::Page => service
                .get_oplog(
                    &owned,
                    Some(OplogIndex::INITIAL),
                    None,
                    10,
                    Some(expected),
                    None,
                    ClaimVisibility::Hidden,
                    auth.clone(),
                    Surface::Rest,
                )
                .await
                .map(|page| page.entries),
            Read::Range => service
                .get_oplog(
                    &owned,
                    Some(OplogIndex::INITIAL),
                    None,
                    10,
                    Some(expected),
                    Some(crate::service::worker::OplogRangeRead {
                        to: OplogIndex::from_u64(10),
                        allowance: None,
                    }),
                    ClaimVisibility::Hidden,
                    auth.clone(),
                    Surface::Rest,
                )
                .await
                .map(|page| page.entries),
            Read::Search => service
                .search_oplog(
                    &owned,
                    None,
                    10,
                    "log".to_string(),
                    Some(expected),
                    ClaimVisibility::Hidden,
                    auth.clone(),
                    Surface::Rest,
                )
                .await
                .map(|page| page.entries),
            Read::Entry => service
                .get_oplog_entry(
                    &owned,
                    OplogIndex::INITIAL,
                    None,
                    Some(expected),
                    ClaimVisibility::Hidden,
                    auth.clone(),
                    Surface::Rest,
                )
                .await
                .map(|entry| vec![PublicOplogPageEntry::Included(entry)]),
        };
        entries.map(|entries| {
            entries
                .into_iter()
                .map(|entry| match entry {
                    PublicOplogPageEntry::Included(entry) => match entry.entry {
                        PublicOplogEntry::Log(log) => log.message,
                        other => panic!("unexpected entry {other:?}"),
                    },
                    PublicOplogPageEntry::Omitted(_) => panic!("unexpected omitted entry"),
                })
                .collect::<Vec<_>>()
        })
    };
    // Delete and create again while the decision's audit record is on its way to the registry.
    let racing = async {
        if recreation == Recreation::WhileTheAuditRecordIsWritten {
            tokio::time::timeout(BARRIER_TIMEOUT, sink.parked.acquire())
                .await
                .expect("the oplog read must write an audit record after the fingerprint check")
                .unwrap()
                .forget();
            recreate();
            sink.release.add_permits(1);
        }
    };
    let (result, ()) = tokio::join!(reading, racing);
    Outcome {
        expected,
        recreated,
        result,
    }
}

/// The REST status of a failed read.
fn http_status(error: WorkerServiceError) -> poem::http::StatusCode {
    use poem::IntoResponse;
    crate::api::common::ApiEndpointError::from(error)
        .into_response()
        .status()
}

async fn assert_not_found_after_a_recreation_in_its_window(read: Read) {
    let outcome = read_with_recreation(read, Recreation::WhileTheAuditRecordIsWritten).await;
    match outcome.result {
        Err(error) => assert_eq!(
            http_status(error),
            poem::http::StatusCode::NOT_FOUND,
            "{read:?}: a read of {} must not find the new incarnation {}",
            outcome.expected.0,
            outcome.recreated.0
        ),
        Ok(messages) => panic!(
            "{read:?}: expected not found for {}, but got the entries of the new incarnation {}: \
             {messages:?}",
            outcome.expected.0, outcome.recreated.0
        ),
    }
}

#[test]
async fn a_page_read_is_not_found_after_a_recreation_in_its_window() {
    assert_not_found_after_a_recreation_in_its_window(Read::Page).await;
}

#[test]
async fn a_range_read_is_not_found_after_a_recreation_in_its_window() {
    assert_not_found_after_a_recreation_in_its_window(Read::Range).await;
}

#[test]
async fn an_entry_read_is_not_found_after_a_recreation_in_its_window() {
    assert_not_found_after_a_recreation_in_its_window(Read::Entry).await;
}

#[test]
async fn a_search_is_not_found_after_a_recreation_in_its_window() {
    assert_not_found_after_a_recreation_in_its_window(Read::Search).await;
}

/// Controls: without a recreation the read returns the expected incarnation, and a recreation
/// before the fingerprint check gives not found.
#[test]
async fn controls_without_the_race() {
    for read in [Read::Page, Read::Range, Read::Entry, Read::Search] {
        let outcome = read_with_recreation(read, Recreation::Never).await;
        let messages = outcome.result.expect("the read succeeds");
        assert!(!messages.is_empty());
        assert!(
            messages
                .iter()
                .all(|message| *message == outcome.expected.0.to_string()),
            "{read:?}: {messages:?}"
        );

        let outcome = read_with_recreation(read, Recreation::BeforeTheRead).await;
        assert!(
            matches!(outcome.result, Err(WorkerServiceError::AgentNotFound(_))),
            "{read:?}: a stale fingerprint before the check is not found"
        );
    }
}
