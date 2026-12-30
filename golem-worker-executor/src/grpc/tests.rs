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
use golem::workerexecutor::v1::get_oplog_entry_response::Result as Frame;
use test_r::test;

fn sample_scan() -> golem::workerexecutor::v1::OplogEntryScan {
    golem::workerexecutor::v1::OplogEntryScan {
        revision_scan: Some(golem::worker::OplogRevisionScan {
            next_oplog_index: 7,
            component_revision: 2,
        }),
        scan: None,
    }
}

/// The frames of a read: the scan frame first, then the chunks.
async fn frame_chunks(encoded: Option<Vec<u8>>, chunk_size: usize) -> Vec<Vec<u8>> {
    let mut frames = oplog_entry_frames(sample_scan(), encoded, chunk_size, ())
        .map(|frame| frame.expect("frame").result)
        .collect::<Vec<_>>()
        .await
        .into_iter();
    assert_eq!(frames.next(), Some(Some(Frame::Scan(sample_scan()))));
    frames
        .map(|frame| match frame {
            Some(Frame::Chunk(chunk)) => chunk,
            other => panic!("expected a chunk frame, got {other:?}"),
        })
        .collect()
}

#[test]
async fn oplog_entry_frames_split_the_encoded_entry_into_chunks_of_the_chunk_size() {
    let encoded: Vec<u8> = (0..=10u8).collect();

    let chunks = frame_chunks(Some(encoded.clone()), 4).await;
    assert_eq!(
        chunks,
        vec![vec![0, 1, 2, 3], vec![4, 5, 6, 7], vec![8, 9, 10]]
    );

    let chunks = frame_chunks(Some(encoded[..8].to_vec()), 4).await;
    assert_eq!(chunks, vec![vec![0, 1, 2, 3], vec![4, 5, 6, 7]]);

    assert!(frame_chunks(None, 4).await.is_empty());
}

#[test]
async fn oplog_entry_frames_hold_the_admission_until_the_stream_is_dropped() {
    let reads = Arc::new(Semaphore::new(1));
    let admission = reads.clone().acquire_owned().await.unwrap();
    let mut frames = Box::pin(oplog_entry_frames(
        sample_scan(),
        Some(vec![0; 12]),
        4,
        admission,
    ));

    assert!(frames.next().await.is_some());
    assert!(frames.next().await.is_some());
    assert_eq!(reads.available_permits(), 0);

    drop(frames);
    assert_eq!(reads.available_permits(), 1);
}

mod caller_decoding {
    use super::*;
    use crate::test_callers::sample_caller;
    use golem_api_grpc::proto::golem::component as proto;
    use golem_common::model::caller::Caller;
    use test_r::test;

    #[test]
    fn extract_caller_refuses_a_missing_caller() {
        let error = extract_caller(&None).unwrap_err();
        assert!(error.to_string().contains("caller is missing"), "{error}");
    }

    #[test]
    fn extract_caller_refuses_a_caller_that_does_not_decode() {
        let valid: proto::Caller = sample_caller().into();

        let mut bad_claims = valid.clone();
        let Some(proto::principal::Value::User(user)) = bad_claims
            .original
            .as_mut()
            .and_then(|principal| principal.value.as_mut())
        else {
            panic!("the sample caller starts with a user");
        };
        user.claims = "[1]".to_string();
        let error = extract_caller(&Some(bad_claims)).unwrap_err();
        assert!(
            error.to_string().contains("caller does not decode"),
            "{error}"
        );

        let mut out_of_range_time = valid.clone();
        let Some(proto::principal::Value::User(user)) = out_of_range_time
            .original
            .as_mut()
            .and_then(|principal| principal.value.as_mut())
        else {
            panic!("the sample caller starts with a user");
        };
        user.authenticated_at = Some(prost_types::Timestamp {
            seconds: -1,
            nanos: 0,
        });
        let error = extract_caller(&Some(out_of_range_time)).unwrap_err();
        assert!(
            error.to_string().contains("caller does not decode"),
            "{error}"
        );

        let mut empty_principal = valid;
        empty_principal.immediate = Some(proto::Principal { value: None });
        let error = extract_caller(&Some(empty_principal)).unwrap_err();
        assert!(
            error.to_string().contains("caller does not decode"),
            "{error}"
        );
    }

    #[test]
    fn extract_caller_decodes_a_valid_caller() {
        let caller = sample_caller();
        let decoded = extract_caller(&Some(caller.clone().into())).unwrap();
        assert_eq!(decoded, caller);
    }

    /// A route session delete names the caller of its route request: without one it is refused,
    /// and with one its cancel records exactly that caller.
    #[test]
    fn export_stream_control_requires_its_caller() {
        use crate::worker::durable_stream_slots::ExportStreamControlRequest;
        use golem_api_grpc::proto::golem::workerexecutor::v1::ExportStreamControl;

        let control = |caller: Option<Caller>| ExportStreamControl {
            session: "session".to_string(),
            slot: None,
            expected_method: "DELETE".to_string(),
            route_scope: "scope".to_string(),
            caller: caller.map(Into::into),
            invocation_key: None,
            slot_writable: None,
        };
        let Err(error) = ExportStreamControlRequest::try_from(control(None)) else {
            panic!("a route session delete without a caller was accepted");
        };
        assert!(error.to_string().contains("caller is missing"), "{error}");
        let Ok(request) = ExportStreamControlRequest::try_from(control(Some(sample_caller())))
        else {
            panic!("a route session delete with a caller was refused");
        };
        assert_eq!(request.requester, sample_caller());
    }

    #[test]
    fn can_start_worker_refuses_a_missing_caller() {
        use crate::grpc::invocation::CanStartWorker;
        use golem_api_grpc::proto::golem::worker::InvocationStart;
        use golem_api_grpc::proto::golem::workerexecutor::v1::{
            DeliverCardTransferRequest, GetFileContentsRequest,
        };

        let start = InvocationStart::default();
        assert!(start.caller().is_err());
        let file_contents = GetFileContentsRequest::default();
        assert!(file_contents.caller().is_err());

        let with_caller = InvocationStart {
            caller: Some(sample_caller().into()),
            ..Default::default()
        };
        assert_eq!(with_caller.caller().unwrap(), sample_caller());

        // A card transfer has no caller field and is explicitly anonymous.
        assert_eq!(
            DeliverCardTransferRequest::default().caller().unwrap(),
            Caller::anonymous()
        );
    }
}
