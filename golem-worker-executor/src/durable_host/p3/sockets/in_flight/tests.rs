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

use super::super::tcp::{DurableTcpSendConsumer, TcpSendReply};
use super::OpenTcpStream;
use crate::durable_host::TcpSocketStreamDirection;
use crate::durable_host::attribution::InvocationKey;
use crate::durable_host::concurrent::demand_channel;
use crate::durable_host::p3::http::in_flight::HostEnds;
use crate::durable_host::runtime_image::codec::{Decline, TcpStreamImage};
use crate::durable_host::runtime_image::suspended::FeedingCall;
use bytes::Bytes;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::{
    DurableFunctionType, DurableInvocationId, OplogEntry, OplogIndex,
};
use golem_common::model::{InvocationId, Timestamp};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use test_r::test;
use wasmtime::component::StreamReader;
use wasmtime::{Engine, Store};

const INVOCATION: u64 = 2;
const RECEIVE: u64 = 5;

fn index(at: u64) -> OplogIndex {
    OplogIndex::from_u64(at)
}

/// The receive call at [`RECEIVE`], made in the custom durable invocation `owner`, if any.
fn receive(owner: Option<u64>) -> BTreeMap<OplogIndex, OplogEntry> {
    let start = OplogEntry::Start {
        timestamp: Timestamp::now_utc(),
        parent_start_index: None,
        function_name: HostFunctionName::P3SocketsTypesTcpSocketReceive,
        invocation_id: Some(DurableInvocationId::new(index(INVOCATION), 1)),
        observational_owner: owner.map(index),
        request: None,
        durable_function_type: DurableFunctionType::WriteRemote,
        span_started: None,
        denial: None,
    };
    BTreeMap::from([(index(RECEIVE), start)])
}

fn opened() -> Arc<OpenTcpStream> {
    opened_to(TcpSocketStreamDirection::Receive)
}

fn opened_to(direction: TcpSocketStreamDirection) -> Arc<OpenTcpStream> {
    let open = OpenTcpStream::new(direction);
    open.belongs_to(Some(InvocationKey::Invocation(InvocationId(
        uuid::Uuid::from_u128(1),
    ))));
    open.opened(index(RECEIVE));
    open
}

fn record(
    open: &OpenTcpStream,
    holds_stream: bool,
) -> Result<(TcpStreamImage, FeedingCall), Decline> {
    open.record(
        &receive(None),
        |key| key.map(|_| index(INVOCATION)),
        holds_stream,
    )
}

fn refusal(result: Result<(TcpStreamImage, FeedingCall), Decline>) -> String {
    result.map(|_| ()).unwrap_err().to_string()
}

#[test]
fn an_image_names_the_chunk_until_the_guest_has_it_and_keeps_what_the_guest_has_not_read() {
    let open = opened();
    open.handling(Some(index(7)));
    let (image, call) = record(&open, true).unwrap();
    assert_eq!(call.undelivered, Some(index(7)));
    assert!(image.buffered.is_empty());

    open.received(Bytes::from_static(b"hello"));
    assert_eq!(open.take_buffered(Some(2)).unwrap(), "he");
    let (image, call) = record(&open, true).unwrap();
    assert_eq!(call.start, index(RECEIVE));
    assert_eq!(call.undelivered, None);
    assert_eq!(image.buffered, b"llo");
    let mut ends = HostEnds::default();
    ends.tcp_stream(&open);
    assert_eq!(ends.unread_bytes(), 3);
    assert_eq!(open.take_buffered(None).unwrap(), "llo");
    assert_eq!(open.take_buffered(Some(8)), None);
}

#[test]
fn a_stream_that_closes_is_in_an_image_only_with_its_result() {
    let open = opened();
    let error = refusal(record(&open, false));
    assert!(error.contains("closed at one end"), "{error}");
    open.ending();
    let error = refusal(record(&open, false));
    assert!(error.contains("being closed"), "{error}");
    open.ended();
    let error = refusal(record(&open, true));
    assert!(error.contains("closed at one end"), "{error}");
    let (_, call) = record(&open, false).unwrap();
    assert_eq!(call.undelivered, None);
}

/// The task of a send records the end of the call while its last reply still waits for the consumer.
#[test]
#[test_r::timeout("30s")]
async fn a_rejected_write_that_the_consumer_sees_after_the_end_leaves_the_call_ended() {
    let open = opened_to(TcpSocketStreamDirection::Send);
    let (demands, mut writes) = demand_channel();
    let consumer = DurableTcpSendConsumer::new(demands, open.clone());
    let config = golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache();
    let mut store = Store::new(&Engine::new(&config).unwrap(), ());
    let guest = StreamReader::new(&mut store, b"late".to_vec()).unwrap();
    store
        .run_concurrent(async |accessor| {
            accessor
                .with(|mut store| guest.pipe(&mut store, consumer))
                .unwrap();
            let write = writes.recv().await.expect("the write of the guest");
            open.handling(Some(index(7)));
            assert!(write.reply.send(TcpSendReply::Rejected).is_ok());
            open.ending();
            open.ended();
            let next = writes.recv().await;
            assert!(next.is_none(), "the consumer saw the rejection and is gone");
        })
        .await
        .unwrap();
    let (_, call) = record(&open, false).unwrap();
    assert_eq!(call.undelivered, None);
}

#[test]
fn a_stream_without_an_invocation_in_flight_or_in_a_custom_invocation_is_in_no_image() {
    let error = refusal(opened().record(&receive(None), |_| None, true));
    assert!(error.contains("no invocation in flight"), "{error}");
    let start_of = |_| Some(index(INVOCATION));
    let error = refusal(opened().record(&receive(Some(3)), start_of, true));
    assert!(error.contains("custom durable invocation"), "{error}");
}

#[test]
fn only_the_two_relays_of_a_recorded_receive_may_have_both_ends_in_the_host() {
    let mut ends = HostEnds::default();
    let (recorded, other) = (opened(), opened());
    let relay = ends.tcp_relay(&recorded);
    let other_relay = ends.tcp_relay(&other);
    let (stream, _) = ends.tcp_stream(&recorded);
    let streams = HashMap::from([(Arc::as_ptr(&recorded), 0)]);

    ends.check_pairs(&[relay, relay], &streams).unwrap();
    for pairs in [
        vec![relay, relay, relay],
        vec![relay, other_relay],
        vec![stream],
        vec![other_relay + 100],
    ] {
        ends.check_pairs(&pairs, &streams).unwrap_err();
    }
}
