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
use crate::durable_host::durable_stream::tests::{TestOplog, identity, registration};
use crate::durable_host::stream_transport::test_output_stream_pair_from;
use crate::services::oplog::Oplog;
use golem_schema::proto::golem::schema::schema_value;
use test_r::test;

/// The `AgentInvocationStarted` of the invocation that returned the stream.
const START: OplogIndex = OplogIndex::INITIAL;

/// How the history keeps the items.
#[derive(Clone, Copy, Debug)]
enum Items {
    Bytes,
    Values,
}

impl Items {
    fn element_type(self) -> SchemaType {
        match self {
            Self::Bytes => SchemaType::u8(),
            Self::Values => SchemaType::u32(),
        }
    }

    fn value(self, item: u8) -> SchemaValue {
        match self {
            Self::Bytes => SchemaValue::U8(item),
            Self::Values => SchemaValue::U32(item.into()),
        }
    }

    fn encode(item: u8) -> Vec<u8> {
        ProtoSchemaValue {
            value: Some(schema_value::Value::U32Value(item.into())),
        }
        .encode_to_vec()
    }

    fn record(self, items: &[u8]) -> StreamItemsPayload {
        match self {
            Self::Bytes => StreamItemsPayload::PackedU8(items.to_vec()),
            Self::Values => {
                StreamItemsPayload::Values(items.iter().copied().map(Self::encode).collect())
            }
        }
    }

    fn recorded(self, item: u8) -> CommittedProducerStreamEventPayload {
        match self {
            Self::Bytes => CommittedProducerStreamEventPayload::PackedU8(item),
            Self::Values => CommittedProducerStreamEventPayload::Value(Self::encode(item)),
        }
    }
}

/// A stream in the result of an invocation, with a history.
struct Fixture {
    items: Items,
    oplog: Arc<TestOplog>,
    producer: Arc<DurableStreamStore>,
    invocation: InvocationId,
    handle: DurableStreamHandle,
    streams: StreamSession,
    /// The offset of each recorded item.
    offsets: Vec<StreamOffset>,
}

impl Fixture {
    /// Records each of `batches` as a drain does: bytes in one entry, and each value in its own.
    async fn new(items: Items, batches: &[&[u8]]) -> Self {
        let identity = identity();
        let invocation = identity.invocation.idempotency_key;
        let oplog = Arc::new(TestOplog::default());
        let producer = DurableStreamStore::load(
            oplog.clone(),
            identity.environment_id,
            identity.agent_id,
            identity.fingerprint,
            None,
        )
        .await
        .unwrap();
        let handle = producer
            .register(
                None,
                registration(
                    &identity,
                    StreamRegistrationCoordinate::Root {
                        invocation_id: identity.invocation.clone(),
                        root_kind: StreamRootKind::MethodResult,
                        recursive_value_path: vec![],
                    },
                    StreamSourceKind::InvocationOutput,
                ),
            )
            .await
            .unwrap()
            .value;
        let mut offsets = Vec::new();
        let entries = batches.iter().flat_map(|batch| match items {
            Items::Bytes => batch.chunks(batch.len()),
            Items::Values => batch.chunks(1),
        });
        for batch in entries {
            let written = producer
                .write_items(
                    None,
                    handle.stream_id,
                    offsets.len() as u64,
                    items.record(batch),
                )
                .await
                .unwrap();
            offsets.extend(written.value);
        }
        let streams = StreamSession::new(
            producer.clone(),
            oplog.clone(),
            StreamRegistrationInvocation::Local(invocation),
            [],
        );
        Self {
            items,
            oplog,
            producer,
            invocation,
            handle,
            streams,
            offsets,
        }
    }

    /// Continues the stream after its first `accepted` items: the guest writes `written` and then
    /// ends the stream.
    async fn continue_after(&self, accepted: usize, written: &[u8]) -> Result<(), SessionError> {
        let start = OutputStart {
            sequence: accepted as u64,
            after: accepted.checked_sub(1).map(|last| self.offsets[last]),
        };
        let (publisher, endpoint) = test_output_stream_pair_from(start, 8).unwrap();
        for item in written {
            publisher
                .publish_item(self.items.value(*item))
                .await
                .unwrap();
        }
        publisher.publish_end().await.unwrap();
        self.streams
            .drain_registered_output(
                self.handle.clone(),
                endpoint,
                Arc::new(SchemaGraph::empty()),
                self.items.element_type(),
            )
            .await
    }

    /// Checks that the history has `items`, each once and in order, and then the end.
    async fn assert_history(&self, items: &[u8]) {
        let events = self
            .producer
            .read_segment(&self.handle, None, None)
            .await
            .unwrap();
        assert_eq!(
            events
                .iter()
                .map(|event| event.producer_sequence)
                .collect::<Vec<_>>(),
            (0..=items.len() as u64).collect::<Vec<_>>()
        );
        assert_eq!(
            events
                .into_iter()
                .map(|event| event.payload)
                .collect::<Vec<_>>(),
            items
                .iter()
                .map(|item| self.items.recorded(*item))
                .chain([CommittedProducerStreamEventPayload::Terminal(
                    StreamTerminal::Finished
                )])
                .collect::<Vec<_>>()
        );
    }

    /// The state of the stream after the host took `accepted` items.
    fn open(&self, accepted: u64) -> OpenOutput {
        self.open_with(accepted, false)
    }

    fn open_with(&self, accepted: u64, holds_streams: bool) -> OpenOutput {
        let open = OpenOutput::default();
        open.bind(OutputDestination {
            producer: self.producer.clone(),
            invocation: self.invocation,
            handle: self.handle.clone(),
            transport_stream_id: 4,
            role: SessionStreamRole::Output,
            holds_streams,
        });
        open.consumed(accepted, false, false);
        open
    }

    async fn postponed(&self, open: &OpenOutput) -> String {
        open.record(self.invocation, START).await.unwrap_err().0
    }

    /// The image of a stream whose history has no end.
    fn image(&self, accepted: u64, last: Option<StreamOffset>) -> StreamOutputImage {
        StreamOutputImage {
            invocation: START,
            role: SessionStreamRole::Output,
            transport_stream_id: 4,
            accepted,
            last,
            ended: false,
            outcome_given: false,
        }
    }

    fn ended_image(&self, accepted: u64, outcome_given: bool) -> StreamOutputImage {
        StreamOutputImage {
            ended: true,
            outcome_given,
            ..self.image(accepted, None)
        }
    }

    async fn fits(&self, image: &StreamOutputImage) -> bool {
        self.streams
            .check_recorded(&self.handle, image)
            .await
            .is_ok()
    }

    /// Checks that the stream, whose history has its end, is not in an image after the host took
    /// `accepted` items, and that such an image does not fit the history.
    async fn assert_end_not_reached(&self, accepted: u64, outcome_given: bool) {
        let open = self.open(accepted);
        if outcome_given {
            open.outcome_given();
        }
        let postponed = self.postponed(&open).await;
        assert!(postponed.contains("not reached again"), "{postponed}");
        assert!(!self.fits(&self.ended_image(accepted, outcome_given)).await);
    }

    /// Checks that the stream, whose history has its end, is in an image after the host took
    /// `accepted` items, and that the image fits the history.
    async fn assert_end_reached(&self, accepted: u64, outcome_given: bool) {
        let open = self.open(accepted);
        if outcome_given {
            open.outcome_given();
        }
        let image = open.record(self.invocation, START).await.unwrap();
        assert_eq!(image, self.ended_image(accepted, outcome_given));
        assert!(self.fits(&image).await);
    }
}

#[test]
#[test_r::timeout("30s")]
async fn a_drain_continues_after_the_items_of_the_image() {
    for items in [Items::Bytes, Items::Values] {
        let fixture = Fixture::new(items, &[&[5, 19]]).await;
        fixture.continue_after(2, &[83, 101]).await.unwrap();
        fixture.assert_history(&[5, 19, 83, 101]).await;
    }
}

#[test]
#[test_r::timeout("30s")]
async fn a_drain_recognizes_the_items_that_the_history_has_after_the_image() {
    for items in [Items::Bytes, Items::Values] {
        // The image of the bytes is in the middle of the first entry.
        let fixture = Fixture::new(items, &[&[5, 19], &[83]]).await;
        fixture.continue_after(1, &[19, 83, 101]).await.unwrap();
        fixture.assert_history(&[5, 19, 83, 101]).await;
    }
}

#[test]
#[test_r::timeout("30s")]
async fn a_drain_rejects_another_item_than_the_history_has_after_the_image() {
    for items in [Items::Bytes, Items::Values] {
        let fixture = Fixture::new(items, &[&[5, 19], &[83]]).await;
        let before = fixture.oplog.current_oplog_index().await;
        fixture
            .continue_after(1, &[19, 84])
            .await
            .expect_err("the history has 83 there");
        assert_eq!(fixture.oplog.current_oplog_index().await, before);
    }
}

#[test]
async fn an_image_of_a_stream_names_its_last_recorded_item() {
    let fixture = Fixture::new(Items::Bytes, &[&[5, 19], &[83]]).await;
    assert_eq!(
        fixture
            .open(3)
            .record(fixture.invocation, START)
            .await
            .unwrap(),
        fixture.image(3, Some(fixture.offsets[2]))
    );

    let empty = Fixture::new(Items::Bytes, &[]).await;
    assert_eq!(
        empty.open(0).record(empty.invocation, START).await.unwrap(),
        empty.image(0, None)
    );
}

#[test]
async fn an_image_waits_for_what_the_guest_handed_over() {
    let fixture = Fixture::new(Items::Bytes, &[&[5, 19]]).await;

    let unrecorded = fixture.postponed(&fixture.open(3)).await;
    assert!(unrecorded.contains("not recorded yet"), "{unrecorded}");

    let writes = fixture.open(2);
    writes.consumed(2, true, false);
    let writes = fixture.postponed(&writes).await;
    assert!(writes.contains("takes an item"), "{writes}");

    let closed = fixture.open(2);
    closed.consumed(2, false, true);
    let closed = fixture.postponed(&closed).await;
    assert!(closed.contains("about to end"), "{closed}");

    let given = fixture.open(2);
    given.outcome_given();
    let given = fixture.postponed(&given).await;
    assert!(given.contains("about to end"), "{given}");
}

#[test]
async fn a_stream_that_no_image_can_continue_postpones_it() {
    let fixture = Fixture::new(Items::Bytes, &[&[5, 19]]).await;

    let unbound = OpenOutput::default();
    unbound.consumed(2, false, false);
    let unbound = fixture.postponed(&unbound).await;
    assert!(unbound.contains("not in its result"), "{unbound}");

    let other = fixture
        .open(2)
        .record(InvocationId(uuid::Uuid::from_u128(7)), START)
        .await
        .unwrap_err()
        .0;
    assert!(other.contains("not in its result"), "{other}");

    let nested = fixture.postponed(&fixture.open_with(2, true)).await;
    assert!(nested.contains("can hold streams"), "{nested}");
}

#[test]
async fn a_cancelled_stream_is_in_an_image_after_the_guest_wrote_the_recorded_items() {
    for items in [Items::Bytes, Items::Values] {
        let fixture = Fixture::new(items, &[&[5, 19]]).await;
        assert!(!fixture.fits(&fixture.ended_image(2, false)).await);
        fixture
            .producer
            .cancel(
                fixture.handle.stream_id,
                2,
                StreamTerminalAuthor::Host,
                StreamTerminal::ConsumerCancelled { details: None },
            )
            .await
            .unwrap();

        fixture.assert_end_not_reached(1, false).await;
        fixture.assert_end_reached(2, false).await;
        // The host took a third item, and the cancel came before it was recorded.
        fixture.assert_end_reached(3, false).await;
        fixture.assert_end_reached(3, true).await;
    }
}

/// A start from an image after the first item finds two more items and the end in the history, and
/// the guest writes them again. An image from before it is done has no drain for the rest.
#[test]
#[test_r::timeout("30s")]
async fn a_finished_stream_is_in_an_image_after_the_guest_ended_it_again() {
    for items in [Items::Bytes, Items::Values] {
        let fixture = Fixture::new(items, &[&[5, 19, 83]]).await;
        fixture.continue_after(3, &[]).await.unwrap();

        fixture.assert_end_not_reached(1, false).await;
        fixture.assert_end_not_reached(2, false).await;
        // The outcome of the stream is not its last item.
        fixture.assert_end_not_reached(2, true).await;
        fixture.assert_end_not_reached(3, false).await;
        fixture.assert_end_reached(3, true).await;
    }
}

#[test]
async fn a_rejected_stream_is_in_an_image_after_the_guest_wrote_the_rejected_item_again() {
    let fixture = Fixture::new(Items::Bytes, &[&[5, 19]]).await;
    fixture
        .producer
        .end(
            None,
            fixture.handle.stream_id,
            2,
            StreamTerminalAuthor::Protocol,
            StreamTerminal::Failed(StreamError::Interrupted("the third item is invalid".into())),
        )
        .await
        .unwrap();

    fixture.assert_end_not_reached(2, false).await;
    fixture.assert_end_reached(3, false).await;
}

#[test]
async fn an_image_fits_a_history_that_has_its_items() {
    let fixture = Fixture::new(Items::Bytes, &[&[5, 19], &[83]]).await;
    let [first, second, third] = fixture.offsets[..] else {
        panic!("three items");
    };

    // The history can have more items than the image.
    assert!(fixture.fits(&fixture.image(0, None)).await);
    assert!(fixture.fits(&fixture.image(1, Some(first))).await);
    assert!(fixture.fits(&fixture.image(2, Some(second))).await);
    assert!(fixture.fits(&fixture.image(3, Some(third))).await);

    assert!(!fixture.fits(&fixture.image(4, Some(third))).await);
    assert!(!fixture.fits(&fixture.image(2, Some(third))).await);
    assert!(!fixture.fits(&fixture.image(2, None)).await);
    let absent = StreamOffset::new(second.producer_oplog_index(), 2);
    assert!(!fixture.fits(&fixture.image(3, Some(absent))).await);
}
