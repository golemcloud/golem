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

use super::super::oplog_page_window;
use super::*;
use crate::service::worker::OplogRangeRead;
use test_r::test;

#[test]
async fn an_oplog_page_without_a_start_requires_permission_for_the_entries_it_gives() {
    let harness = RestHarness::new(AgentMode::Durable);
    harness
        .worker_client
        .set_metadata_component_revision(harness.component_revision);
    let agent_id = harness.keyed_agent_id();
    let owned = harness.owned(&agent_id);
    let auth_ctx = auth_ctx_with_permissions(vec![oplog_target(
        &agent_id,
        OplogResourcePattern::range(Some(1), Some(3)),
    )]);

    harness
        .worker_service
        .get_oplog(
            &owned,
            None,
            None,
            3,
            None,
            None,
            ClaimVisibility::Hidden,
            auth_ctx.clone(),
            Surface::Rest,
        )
        .await
        .unwrap();

    *harness.worker_client.oplog_page_first_index.lock().unwrap() = 10;
    assert!(matches!(
        harness.worker_service.get_oplog(
            &owned, None, None, 3, None, None, ClaimVisibility::Shown, auth_ctx, Surface::Rest,
        ).await,
        Err(WorkerServiceError::AgentAccessDenied { agent_id: id, .. }) if id == agent_id
    ));
    assert_eq!(
        *harness.worker_client.oplog_page_requests.lock().unwrap(),
        vec![(Some(OplogIndex::INITIAL), ClaimVisibility::Hidden)],
        "the unauthorized claims read never dispatches a page RPC"
    );
}

/// The window of a page read is `count` indexes from its start, cut at the `to` of a range
/// read. A window whose end does not fit in a `u64` has no end.
#[test]
fn an_oplog_page_window_is_count_indexes_from_its_start_cut_at_to() {
    let range = |start: u64, end: Option<u64>| OplogResourcePattern::range(Some(start), end);
    assert_eq!(oplog_page_window(1, 3, None), range(1, Some(3)));
    assert_eq!(oplog_page_window(10, 3, Some(11)), range(10, Some(11)));
    assert_eq!(oplog_page_window(10, 3, Some(12)), range(10, Some(12)));
    assert_eq!(oplog_page_window(10, 3, Some(13)), range(10, Some(12)));
    assert_eq!(oplog_page_window(10, 0, None), range(10, Some(10)));
    assert_eq!(oplog_page_window(u64::MAX, 2, None), range(u64::MAX, None));
}

#[test]
async fn an_oplog_page_without_a_start_only_requires_the_effective_window() {
    let harness = RestHarness::new(AgentMode::Durable);
    harness
        .worker_client
        .set_metadata_component_revision(harness.component_revision);
    let agent_id = harness.keyed_agent_id();
    let owned = harness.owned(&agent_id);
    let auth_ctx = auth_ctx_with_permissions(vec![oplog_target(
        &agent_id,
        OplogResourcePattern::range(Some(10), Some(11)),
    )]);

    *harness.worker_client.oplog_page_first_index.lock().unwrap() = 10;
    let read = |fingerprint, auth| {
        harness.worker_service.get_oplog(
            &owned,
            None,
            None,
            3,
            fingerprint,
            Some(OplogRangeRead {
                to: OplogIndex::from_u64(11),
                allowance: None,
            }),
            ClaimVisibility::Shown,
            auth,
            Surface::Rest,
        )
    };
    let page = read(None, auth_ctx.clone()).await.unwrap();
    assert_eq!(page.first_index_in_chunk, 10);

    let expired = WorkerExecutorError::oplog_expired(agent_id, OplogIndex::from_u64(12));
    for error in [WorkerExecutorError::unknown("page unavailable"), expired] {
        *harness.worker_client.oplog_page_error.lock().unwrap() = Some(error.clone());
        assert!(matches!(
            read(None, auth_ctx.clone()).await,
            Err(WorkerServiceError::GolemError(actual)) if actual == error
        ));
    }

    let mismatch = Some(AgentFingerprint::new());
    let denied = auth_ctx_with_permissions(vec![oplog_target(
        &agent_id,
        OplogResourcePattern::range(Some(1), Some(3)),
    )]);
    assert!(matches!(
        read(mismatch, denied).await,
        Err(WorkerServiceError::AgentAccessDenied { .. })
    ));
    assert!(matches!(
        read(mismatch, auth_ctx.clone()).await,
        Err(WorkerServiceError::AgentNotFound(_))
    ));
    assert_eq!(
        *harness.worker_client.oplog_page_requests.lock().unwrap(),
        vec![(Some(OplogIndex::from_u64(10)), ClaimVisibility::Shown); 3],
        "every page RPC uses the authorized start and an expiry never retries"
    );

    harness
        .worker_service
        .get_metadata(&owned, None, AuthCtx::system(), Surface::Rest)
        .await
        .unwrap();
    assert_eq!(
        *harness
            .worker_client
            .metadata_retention_requests
            .lock()
            .unwrap(),
        vec![true, true, true, true, true, false],
    );
}

#[test]
async fn an_oplog_page_for_a_missing_agent_checks_permission_without_dispatching() {
    use golem_common::model::card::owner::EnvironmentOwnerPattern;
    use golem_common::model::card::{EnvironmentResourcePattern, EnvironmentVerb};

    let harness = RestHarness::new(AgentMode::Durable);
    let agent_id = harness.keyed_agent_id();
    let owned = harness.owned(&agent_id);
    let read = |auth| {
        harness.worker_service.get_oplog(
            &owned,
            None,
            None,
            3,
            None,
            None,
            ClaimVisibility::Shown,
            auth,
            Surface::Rest,
        )
    };
    let grant = |start, end| {
        auth_ctx_with_permissions(vec![
            PermissionTarget::Environment(ClassPermissionTarget {
                owner: EnvironmentOwnerPattern::AnyEnvironments,
                verb: Some(EnvironmentVerb::View),
                resource: EnvironmentResourcePattern::Any,
            }),
            oplog_target(
                &agent_id,
                OplogResourcePattern::range(Some(start), Some(end)),
            ),
        ])
    };
    assert!(matches!(
        read(grant(10, 12)).await,
        Err(WorkerServiceError::AgentAccessDenied { agent_id: id, .. }) if id == agent_id
    ));
    assert!(matches!(
        read(grant(1, 3)).await,
        Err(WorkerServiceError::AgentNotFound(id)) if id == agent_id
    ));
    assert!(
        harness
            .worker_client
            .oplog_page_requests
            .lock()
            .unwrap()
            .is_empty()
    );
}
