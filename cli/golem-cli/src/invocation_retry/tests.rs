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
use async_trait::async_trait;
use bytes::Bytes;
use golem_client::api::WorkerError;
use golem_client::model::{
    ActivatePluginResponse, AgentLogPage, AgentMetadataDto, CompleteParameters,
    DeactivatePluginResponse, DeleteWorkerResponse, ForkWorkerRequest, ForkWorkerResponse,
    GetFilesResponse, GetOplogResponse, OplogInclude, ResumeResponse, RevertWorkerResponse,
    RevertWorkerTarget, SimulateCrashResponse, StoredCard, UpdateWorkerRequest,
    UpdateWorkerResponse,
};
use golem_common::base_model::StreamValuePathStep;
use golem_common::model::oplog::{OplogCursor, PublicOplogEntryRead};
use golem_common::schema::IntoTypedSchemaValue;
use std::sync::atomic::{AtomicU64, Ordering};
use test_r::test;

fn placeholder(kind: HostManagedKind) -> SchemaValue {
    SchemaValue::String(kind.redacted_placeholder().to_string())
}

fn native(value: SchemaValue) -> TypedSchemaValue {
    PublicMethodInput::Native {
        value,
        stream_paths: vec![],
        streams: vec![],
    }
    .into_typed_schema_value()
    .unwrap()
}

fn public_json(raw: &str) -> TypedSchemaValue {
    PublicMethodInput::PublicJson(raw.to_string())
        .into_typed_schema_value()
        .unwrap()
}

fn record(fields: Vec<SchemaValue>) -> SchemaValue {
    SchemaValue::Record { fields }
}

#[test]
fn a_request_keeps_its_parameters() {
    let parameters = record(vec![SchemaValue::S64(5), SchemaValue::String("x".into())]);
    assert_eq!(
        method_parameters(&native(parameters.clone())),
        Ok(parameters)
    );
}

#[test]
fn a_public_json_request_keeps_its_parameters() {
    assert_eq!(
        method_parameters(&public_json(
            r#"{"kind":"record","value":{"fields":[{"kind":"string","value":"x"}]}}"#
        )),
        Ok(record(vec![SchemaValue::String("x".into())]))
    );
}

#[test]
fn a_request_with_a_card_needs_cards() {
    let nested = record(vec![SchemaValue::List {
        elements: vec![SchemaValue::Option {
            inner: Some(Box::new(placeholder(HostManagedKind::PermissionCard))),
        }],
    }]);
    assert_eq!(method_parameters(&native(nested)), Err(Unretryable::Cards));
}

#[test]
fn cards_come_before_host_values() {
    let both = record(vec![
        placeholder(HostManagedKind::Secret),
        placeholder(HostManagedKind::PermissionCard),
    ]);
    assert_eq!(method_parameters(&native(both)), Err(Unretryable::Cards));
}

#[test]
fn cards_come_before_stream_inputs() {
    let streamed = PublicMethodInput::Native {
        value: record(vec![
            SchemaValue::U32(0),
            placeholder(HostManagedKind::PermissionCard),
        ]),
        stream_paths: vec![vec![StreamValuePathStep::RecordField(0)]],
        streams: vec![None],
    }
    .into_typed_schema_value()
    .unwrap();
    assert_eq!(method_parameters(&streamed), Err(Unretryable::Cards));
}

/// After redaction, the record cannot tell an ordinary string that equals a placeholder from the
/// value that the placeholder replaced, so the retry refuses it too.
#[test]
fn a_string_that_equals_a_placeholder_is_refused() {
    let echoed = record(vec![SchemaValue::String(
        HostManagedKind::Secret.redacted_placeholder().to_string(),
    )]);
    assert_eq!(
        method_parameters(&native(echoed)),
        Err(Unretryable::HostValues)
    );
}

#[test]
fn a_request_with_a_secret_or_a_quota_token_needs_host_values() {
    for kind in [HostManagedKind::Secret, HostManagedKind::QuotaToken] {
        assert_eq!(
            method_parameters(&native(record(vec![placeholder(kind)]))),
            Err(Unretryable::HostValues),
            "{kind:?}"
        );
    }
}

#[test]
fn a_request_with_stream_inputs_needs_stream_input() {
    let streamed = PublicMethodInput::Native {
        value: record(vec![SchemaValue::U32(0)]),
        stream_paths: vec![vec![]],
        streams: vec![None],
    }
    .into_typed_schema_value()
    .unwrap();
    assert_eq!(method_parameters(&streamed), Err(Unretryable::StreamInput));
    assert_eq!(
        method_parameters(&public_json(
            r#"{"kind":"record","value":{"fields":[{"kind":"stream","value":{"provisionalRef":"00000000-0000-4000-8000-000000000011"}}]}}"#
        )),
        Err(Unretryable::StreamInput)
    );
}

/// An oplog that grows by `GROWTH` entries on every read and never holds the original's start.
/// Its search pages match nothing and always give a cursor.
struct GrowingOplog {
    reads: AtomicU64,
}

const FIRST_LAST_INDEX: u64 = 10;
const GROWTH: u64 = 5;
const SEARCH_PAGE: u64 = 3;
/// The reads after which the fake gives up, so that an unbounded search fails instead of hanging.
const MAX_READS: u64 = 100;

#[async_trait]
impl WorkerClient for GrowingOplog {
    async fn get_oplog(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: Option<u64>,
        _: u64,
        cursor: Option<&OplogCursor>,
        _: Option<&str>,
        _: Option<&OplogInclude>,
        _: Option<&Uuid>,
        _: Option<u64>,
        _: Option<u64>,
        _: Option<u64>,
    ) -> Result<GetOplogResponse, golem_client::Error<WorkerError>> {
        let reads = self.reads.fetch_add(1, Ordering::SeqCst);
        assert!(reads < MAX_READS, "the search does not end");
        let start = cursor.map_or(1, |cursor| cursor.next_oplog_index);
        Ok(GetOplogResponse {
            entries: vec![],
            next: Some(OplogCursor {
                next_oplog_index: start + SEARCH_PAGE,
                current_component_revision: 0,
                query_hash: String::new(),
            }),
            first_index_in_chunk: start,
            last_index: FIRST_LAST_INDEX + reads * GROWTH,
            scan: None,
        })
    }

    async fn get_oplog_entry(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: u64,
        _: Option<u64>,
        _: Option<&OplogInclude>,
        _: Option<&Uuid>,
        _: Option<&str>,
        _: Option<u64>,
        _: Option<u64>,
    ) -> Result<PublicOplogEntryRead, golem_client::Error<WorkerError>> {
        unimplemented!()
    }

    async fn get_agent_log(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: u64,
        _: Option<&OplogCursor>,
        _: Option<&Uuid>,
    ) -> Result<AgentLogPage, golem_client::Error<WorkerError>> {
        unimplemented!()
    }

    async fn get_worker_metadata(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: Option<&Uuid>,
    ) -> Result<AgentMetadataDto, golem_client::Error<WorkerError>> {
        unimplemented!()
    }

    async fn delete_worker(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: Option<&Uuid>,
    ) -> Result<DeleteWorkerResponse, golem_client::Error<WorkerError>> {
        unimplemented!()
    }

    async fn complete_promise(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: &CompleteParameters,
    ) -> Result<bool, golem_client::Error<WorkerError>> {
        unimplemented!()
    }

    async fn simulate_crash(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: Option<&Uuid>,
    ) -> Result<SimulateCrashResponse, golem_client::Error<WorkerError>> {
        unimplemented!()
    }

    async fn resume_worker(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: Option<&Uuid>,
    ) -> Result<ResumeResponse, golem_client::Error<WorkerError>> {
        unimplemented!()
    }

    async fn update_worker(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: Option<&Uuid>,
        _: &UpdateWorkerRequest,
    ) -> Result<UpdateWorkerResponse, golem_client::Error<WorkerError>> {
        unimplemented!()
    }

    async fn get_files(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: &str,
        _: Option<&Uuid>,
        _: Option<bool>,
    ) -> Result<GetFilesResponse, golem_client::Error<WorkerError>> {
        unimplemented!()
    }

    async fn get_agent_wallet(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: Option<&Uuid>,
    ) -> Result<Vec<StoredCard>, golem_client::Error<WorkerError>> {
        unimplemented!()
    }

    async fn get_file_content(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: &str,
        _: Option<&Uuid>,
        _: Option<bool>,
    ) -> Result<(Bytes, reqwest::header::HeaderMap), golem_client::Error<WorkerError>> {
        unimplemented!()
    }

    async fn activate_plugin(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: i32,
        _: Option<&Uuid>,
    ) -> Result<ActivatePluginResponse, golem_client::Error<WorkerError>> {
        unimplemented!()
    }

    async fn deactivate_plugin(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: i32,
        _: Option<&Uuid>,
    ) -> Result<DeactivatePluginResponse, golem_client::Error<WorkerError>> {
        unimplemented!()
    }

    async fn revert_worker(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: Option<&Uuid>,
        _: &RevertWorkerTarget,
    ) -> Result<RevertWorkerResponse, golem_client::Error<WorkerError>> {
        unimplemented!()
    }

    async fn fork_worker(
        &self,
        _: &Uuid,
        _: &Uuid,
        _: Option<&Uuid>,
        _: &ForkWorkerRequest,
    ) -> Result<ForkWorkerResponse, golem_client::Error<WorkerError>> {
        unimplemented!()
    }
}

/// The original finished before the retry started, so its start is not after the last entry that
/// the first page saw; the search stops there even when the log keeps growing.
#[test]
async fn the_search_for_the_start_ends_at_the_first_end_of_the_oplog() {
    let oplog = GrowingOplog {
        reads: AtomicU64::new(0),
    };
    let original = OwnedInvocationId::new(
        AgentId(Uuid::from_u128(1)),
        InvocationId(Uuid::from_u128(2)),
    );
    let error = recorded_request(
        &oplog,
        &Uuid::from_u128(3),
        &AgentId(Uuid::from_u128(1)),
        &Uuid::from_u128(4),
        &original,
        SEARCH_PAGE,
        1024,
    )
    .await
    .expect_err("the oplog has no start of the original");
    assert!(
        matches!(
            error.downcast_ref::<RetryError>(),
            Some(RetryError::NotStarted { .. })
        ),
        "{error:?}"
    );
    assert_eq!(
        oplog.reads.load(Ordering::SeqCst),
        FIRST_LAST_INDEX.div_ceil(SEARCH_PAGE),
        "the search reads the pages up to the first end of the oplog only"
    );
}
