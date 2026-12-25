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
use test_r::test;

use crate::services::golem_config::GolemConfig;
use crate::services::oplog::retention::test_oplog::{RetainedOplog, dated_entry, idx};
use crate::storage::keyvalue::KeyValueStorageError;
use crate::storage::keyvalue::fault_injecting::{
    FaultInjectingKeyValueStorage, KeyValueStorageFaults,
};
use crate::storage::keyvalue::memory::InMemoryKeyValueStorage;
use golem_common::model::caller::Caller;
use golem_common::model::card::{InvocationWalletPin, WalletVersionToken};
use golem_common::model::invocation_context::TraceId;
use golem_common::model::oplog::payload::OplogPayload;
use golem_common::model::retry_policy::RetryPolicyState;
use golem_common::model::{InvocationRequestOperation, StoredAgentInvocationPayload, Timestamp};

struct Retained {
    oplog: RetainedOplog,
    status: AgentStatusRecord,
    config: Arc<GolemConfig>,
}

impl Retained {
    async fn new(entries: Vec<OplogEntry>) -> Self {
        Self::with_oplog(RetainedOplog::new().await, entries).await
    }

    /// The services over a retention record whose reads fail as `faults` decides.
    async fn with_faults(entries: Vec<OplogEntry>) -> (Self, KeyValueStorageFaults) {
        let faults = KeyValueStorageFaults::default();
        let oplog =
            RetainedOplog::with_key_value_storage(Arc::new(FaultInjectingKeyValueStorage::new(
                Arc::new(InMemoryKeyValueStorage::new()),
                faults.clone(),
            )))
            .await;
        (Self::with_oplog(oplog, entries).await, faults)
    }

    async fn with_oplog(oplog: RetainedOplog, entries: Vec<OplogEntry>) -> Self {
        let status = crate::worker::status::update_status_with_new_entries(
            AgentMode::Durable,
            Default::default(),
            std::iter::once(oplog.create_entry())
                .chain(entries.iter().cloned())
                .enumerate()
                .map(|(i, e)| (idx(i as u64 + 1), e))
                .collect(),
            &Default::default(),
        )
        .unwrap()
        .unwrap();
        oplog
            .add(std::iter::once(oplog.create_entry()).chain(entries))
            .await;
        Self {
            oplog,
            status,
            config: Arc::new(GolemConfig::default()),
        }
    }
}

fn unavailable() -> KeyValueStorageError {
    KeyValueStorageError::Transient("the retention record does not read".to_string())
}

fn error(index: u64, retry_from: u64) -> OplogEntry {
    OplogEntry::Error {
        timestamp: Timestamp::from(index),
        entity_parent_start_index: None,
        kind: OplogErrorKind::Invocation,
        invocation_id: None,
        error: AgentError::Unknown("failed".to_string()),
        retry_from: idx(retry_from),
        retry_policy_state: None,
        retry_at: None,
        retrying_start_index: None,
    }
}

impl HasOplogService for Retained {
    fn oplog_service(&self) -> Arc<dyn OplogService> {
        self.oplog.service.clone()
    }
}

impl HasConfig for Retained {
    fn config(&self) -> Arc<GolemConfig> {
        self.config.clone()
    }
}

fn stderr(message: &str) -> OplogEntry {
    OplogEntry::Log {
        timestamp: Timestamp::now_utc(),
        invocation: None,
        parent_start_index: None,
        level: LogLevel::Stderr,
        context: String::new(),
        message: message.to_string(),
        trace_context: None,
    }
}

fn started() -> OplogEntry {
    OplogEntry::AgentInvocationStarted {
        ancestors: Default::default(),
        timestamp: Timestamp::now_utc(),
        invocation_id: uuid::Uuid::from_u128(1).into(),
        operation: Box::new(InvocationRequestOperation::SaveSnapshot),
        payload: OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::SaveSnapshot {
            caller: Caller::anonymous(),
        })),
        trace_id: TraceId::generate(),
        trace_states: Vec::new(),
        invocation_context: Vec::new(),
        wallet_pin: Box::new(InvocationWalletPin {
            wallet_token: WalletVersionToken {
                wallet_id_hash: [0; 32],
                generation: 0,
            },
            pinned_card_ids: Vec::new(),
            scope_card_id: None,
        }),
    }
}

#[test]
async fn retries_keep_the_first_diagnostics_and_the_latest_error_across_a_checkpoint() {
    let retained = Retained::new(vec![started(), stderr("first"), error(4, 2)]).await;
    let bytes = golem_common::serialization::serialize(&retained.status).unwrap();
    let mut latest = error(6, 2);
    if let OplogEntry::Error { error, .. } = &mut latest {
        *error = AgentError::Unknown("latest".into());
    }
    let suffix = [(idx(5), stderr("later")), (idx(6), latest)];
    retained
        .oplog
        .add(suffix.iter().map(|(_, entry)| entry.clone()))
        .await;
    let mut status = crate::worker::status::update_status_with_new_entries(
        AgentMode::Durable,
        golem_common::serialization::decode(&bytes).unwrap(),
        suffix.into(),
        &Default::default(),
    )
    .unwrap()
    .unwrap();
    status.status = AgentStatus::Failed;
    let last = last_error(
        &retained,
        &retained.oplog.owned_agent_id,
        AgentMode::Durable,
        &status,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(last.stderr, "first");
    assert_eq!(last.error, AgentError::Unknown("latest".into()));
    assert_eq!(last.retry_from, idx(2));
}

#[test]
async fn the_folded_last_error_expires_at_the_retained_start() {
    let retained = Retained::new(vec![
        OplogEntry::Error {
            timestamp: Timestamp::from(2),
            entity_parent_start_index: None,
            kind: OplogErrorKind::Invocation,
            invocation_id: None,
            error: AgentError::Unknown("below".to_string()),
            retry_from: idx(1),
            retry_policy_state: None,
            retry_at: None,
            retrying_start_index: None,
        },
        dated_entry(3),
        dated_entry(4),
        dated_entry(5),
    ])
    .await;
    let status = AgentStatusRecord {
        status: AgentStatus::Failed,
        ..retained.status.clone()
    };
    let last = || {
        last_error(
            &retained,
            &retained.oplog.owned_agent_id,
            AgentMode::Durable,
            &status,
        )
    };
    assert_eq!(
        last().await.unwrap().map(|last| last.error),
        Some(AgentError::Unknown("below".to_string()))
    );
    retained.oplog.advance(3).await;
    let expired = last().await.unwrap_err();
    assert!(
        matches!(
            &expired.error,
            crate::services::oplog::OplogReadError::Expired { retained_start }
                if *retained_start == idx(3)
        ),
        "{:?}",
        expired.error
    );
}

#[test]
async fn a_boundary_after_the_retained_start_gives_no_last_error() {
    let retained =
        Retained::new(vec![error(2, 1), dated_entry(3), started(), dated_entry(5)]).await;
    retained.oplog.advance(3).await;
    let failed = AgentStatusRecord {
        status: AgentStatus::Failed,
        ..retained.status.clone()
    };
    assert_eq!(
        last_error(
            &retained,
            &retained.oplog.owned_agent_id,
            AgentMode::Durable,
            &failed,
        )
        .await
        .unwrap()
        .map(|last| last.error),
        None
    );
}

#[test]
async fn a_running_agent_with_a_retry_state_gives_no_expired_error() {
    let retained = Retained::new(vec![error(2, 1), dated_entry(3), dated_entry(4)]).await;
    retained.oplog.advance(3).await;
    let running = AgentStatusRecord {
        status: AgentStatus::Running,
        current_retry_state: [(idx(2), RetryPolicyState::Counter(1))]
            .into_iter()
            .collect(),
        ..retained.status.clone()
    };
    assert_eq!(
        last_error(
            &retained,
            &retained.oplog.owned_agent_id,
            AgentMode::Durable,
            &running,
        )
        .await
        .unwrap()
        .map(|last| last.error),
        None
    );
}

#[test]
async fn diagnostics_exclude_attempts_that_started_below_the_retained_start() {
    let retained = Retained::new(vec![
        stderr("old"),
        started(),
        stderr("new"),
        started(),
        stderr("tail"),
    ])
    .await;
    let logs = || {
        recover_stderr_logs(
            &retained,
            &retained.oplog.owned_agent_id,
            AgentMode::Durable,
            &retained.status.history.stderr.logs,
        )
    };
    assert_eq!(logs().await, "newtail");
    retained.oplog.advance(4).await;
    assert_eq!(logs().await, "tail");
}

#[test]
async fn a_retention_that_does_not_read_is_the_last_error() {
    let (retained, faults) = Retained::with_faults(vec![error(2, 1)]).await;
    let status = AgentStatusRecord {
        status: AgentStatus::Failed,
        ..retained.status.clone()
    };
    faults.fail("read_retention", 1, unavailable());

    let last = last_error(
        &retained,
        &retained.oplog.owned_agent_id,
        AgentMode::Durable,
        &status,
    )
    .await
    .unwrap_err();
    assert!(
        last.is_transient()
            && last
                .to_string()
                .contains("the retention record does not read"),
        "{last:?}"
    );
}

#[test]
async fn a_retention_that_does_not_read_gives_no_stderr() {
    let (retained, faults) = Retained::with_faults(vec![started(), stderr("tail")]).await;
    faults.fail("read_retention", 1, unavailable());

    assert_eq!(
        recover_stderr_logs(
            &retained,
            &retained.oplog.owned_agent_id,
            AgentMode::Durable,
            &retained.status.history.stderr.logs,
        )
        .await,
        ""
    );
}

#[test]
async fn an_unreadable_log_keeps_the_later_diagnostics() {
    let (retained, faults) = Retained::with_faults(vec![
        started(),
        stderr("older"),
        dated_entry(4),
        stderr("ta"),
        stderr("il"),
    ])
    .await;
    faults.fail_after("read_retention", 2, 1, unavailable());
    let reads_before = faults.calls("read_retention");

    assert_eq!(
        recover_stderr_logs(
            &retained,
            &retained.oplog.owned_agent_id,
            AgentMode::Durable,
            &retained.status.history.stderr.logs,
        )
        .await,
        "tail"
    );
    assert_eq!(faults.calls("read_retention") - reads_before, 3);
}
